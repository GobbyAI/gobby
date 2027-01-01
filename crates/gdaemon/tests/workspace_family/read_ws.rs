use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::task::{Context, Waker};
use std::time::Duration;

use gobby_core::admission::{Caller, Confinement};
use gobby_core::family::PublishRefused;
use gobby_core::family::websocket::{
    WsConnection, WsConnectionId, WsFrame, WsSchedule, WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use gobby_terminals::{
    WorkspaceEventScope, WorkspaceOpError, WorkspaceRead, WorkspaceReadPorts,
    WorkspaceReadSelection, WorkspaceReadSnapshot, WorkspaceSubscription,
};
use serde_json::{Value, json};
use tokio::sync::{Notify, Semaphore, mpsc};
use tokio_tungstenite::tungstenite::Message;

use super::{
    ClaimMatch, ConfigEpoch, ContextHandles, Extensions, FamilyContext, READ_TYPES, RouteBackend,
    RouteTable, TERMINAL_FAMILY, WORKSPACE_OP, routes,
};

const PROJECT: &str = "signed-project";
const OTHER: &str = "foreign-project";

struct Socket(mpsc::UnboundedSender<Value>);

impl WsSender for Socket {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        let result = match frame {
            WsFrame::Text(text) => self
                .0
                .send(serde_json::from_str(&text).unwrap())
                .map_err(|_| WsSendRefused),
            _ => panic!("fixture expects a JSON text frame"),
        };
        Box::pin(async move { result })
    }

    fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Default)]
struct Broker {
    sockets: HashMap<WsConnectionId, Arc<Socket>>,
    subscriptions: HashMap<WsConnectionId, WorkspaceSubscription>,
    attempts: usize,
}

#[derive(Default)]
struct Fixture {
    broker: Mutex<Broker>,
    reads: Mutex<Vec<WorkspaceReadSelection>>,
    pause_reads: Option<Semaphore>,
    read_started: Notify,
    refuse_registration: bool,
}

impl Fixture {
    fn connect(&self, id: u64, confined: bool) -> (WsConnection, mpsc::UnboundedReceiver<Value>) {
        let (sender, frames) = mpsc::unbounded_channel();
        let sender = Arc::new(Socket(sender));
        let id = WsConnectionId::new(id);
        self.broker
            .lock()
            .unwrap()
            .sockets
            .insert(id, sender.clone());
        let caller = if confined {
            Caller::BrowserConfined(Confinement {
                user_id: "fixture-user".into(),
                project_id: PROJECT.into(),
                session_id: Some("fixture-session".into()),
                run_id: Some("fixture-run".into()),
                expires_at: i64::MAX,
            })
        } else {
            Caller::ApiKey {
                user_id: "fixture-user".into(),
                machine_id: "fixture-machine".into(),
                key_id: "fixture-key".into(),
            }
        };
        (WsConnection { id, caller, sender }, frames)
    }

    fn subscriptions(&self) -> HashMap<WsConnectionId, WorkspaceSubscription> {
        self.broker.lock().unwrap().subscriptions.clone()
    }
}

impl WorkspaceReadPorts for Fixture {
    fn read(
        &self,
        selection: WorkspaceReadSelection,
        _confined: bool,
    ) -> BoxFut<'_, Result<WorkspaceReadSnapshot, WorkspaceOpError>> {
        Box::pin(async move {
            self.reads.lock().unwrap().push(selection.clone());
            self.read_started.notify_one();
            if let Some(gate) = &self.pause_reads {
                gate.acquire().await.unwrap().forget();
            }
            let (id, owner, projects, bad_pane): (&str, Option<&str>, &[_], bool) =
                match selection.workspace.as_deref() {
                    Some("foreign") => ("foreign", Some(OTHER), &[OTHER], false),
                    Some("mixed") => ("mixed", Some(PROJECT), &[PROJECT, OTHER], false),
                    Some("orphan") => ("orphan", Some(PROJECT), &[PROJECT], true),
                    Some("local") => ("local", Some(PROJECT), &[PROJECT], false),
                    None if selection.project_id.as_deref() == Some(PROJECT) => {
                        ("project-default", Some(PROJECT), &[], false)
                    }
                    None => ("node-default", None, &[], false),
                    Some(_) => {
                        return Err(WorkspaceOpError {
                            code: "not_found",
                            reason: "Fixture workspace not found".into(),
                        });
                    }
                };
            let tabs = projects.iter().enumerate().map(|(index, project)| json!({"id":format!("tab-{index}"),"workspace_id":id,"project_id":project})).collect();
            let panes = if bad_pane {
                vec![json!({"id":"pane","tab_id":"foreign-tab"})]
            } else {
                Vec::new()
            };
            Ok(WorkspaceReadSnapshot {
                workspace: json!({"id":id,"node_ref":1,"default_project_id":owner}),
                tabs,
                panes,
                watermark: json!({"epoch":"fixture-epoch","seq":7}),
            })
        })
    }

    fn subscribe(
        &self,
        connection: WsConnectionId,
        _sender: &dyn WsSender,
        subscription: WorkspaceSubscription,
    ) -> Result<(), PublishRefused> {
        let mut broker = self.broker.lock().unwrap();
        broker.attempts += 1;
        if self.refuse_registration {
            return Err(PublishRefused);
        }
        broker.subscriptions.insert(connection, subscription);
        Ok(())
    }

    fn publish(&self, workspace_id: &str, scope: WorkspaceEventScope<'_>, event: Value) {
        let broker = self.broker.lock().unwrap();
        for (connection, subscription) in &broker.subscriptions {
            if subscription.selects(workspace_id, scope) {
                broker.sockets[connection].0.send(event.clone()).unwrap();
            }
        }
    }
}

fn request(kind: &str, request_id: &str, workspace: Option<&str>) -> Value {
    let mut message = json!({"type":kind,"request_id":request_id});
    if let Some(workspace) = workspace {
        message["workspace"] = json!(workspace);
    }
    message
}

async fn next(frames: &mut mpsc::UnboundedReceiver<Value>) -> Value {
    tokio::time::timeout(Duration::from_secs(3), frames.recv())
        .await
        .expect("fixture frame deadline")
        .expect("fixture socket is open")
}

fn read_context(handler: WorkspaceRead) -> Arc<FamilyContext> {
    let mut extensions = Extensions::new();
    extensions.insert(handler);
    Arc::new(ContextHandles::new(None, ConfigEpoch::unpublished()).context(extensions))
}

async fn dispatch_read(
    table: &RouteTable,
    socket: &WsConnection,
    kind: &'static str,
    frame: Value,
) {
    let ClaimMatch::Claimed(claim) = table.websocket().lookup(kind) else {
        panic!("bound Native terminal family must claim {kind}");
    };
    assert_eq!(claim.family, TERMINAL_FAMILY);
    assert!(matches!(
        (claim.claim.schedule)(&frame),
        WsSchedule::OffLoop { chain_key } if chain_key == "workspace"
    ));
    claim.port.handle(socket, kind, frame).await.unwrap();
}

#[tokio::test]
async fn workspace_read_claims_dispatch_when_bound_and_proxy_when_unbound() {
    let fixture = Arc::new(Fixture::default());
    let context = read_context(WorkspaceRead::new(fixture.clone()));
    let unbound = routes(
        RouteBackend::Native,
        Arc::new(FamilyContext::unconfigured()),
    );
    let proxy = routes(RouteBackend::Proxy, context.clone());
    let compare = routes(RouteBackend::Compare, context.clone());
    for table in [&unbound, &proxy, &compare] {
        for kind in READ_TYPES {
            assert!(matches!(
                table.websocket().lookup(kind),
                ClaimMatch::Unclaimed
            ));
        }
    }

    let bound = routes(RouteBackend::Native, context);
    assert!(matches!(
        bound.websocket().lookup(WORKSPACE_OP),
        ClaimMatch::Unclaimed
    ));
    let (socket, mut frames) = fixture.connect(1, true);
    for kind in READ_TYPES {
        dispatch_read(&bound, &socket, kind, request(kind, kind, Some("local"))).await;
        let reply = next(&mut frames).await;
        assert_eq!(reply["type"], "workspace_snapshot");
        assert_eq!(reply["request_id"], kind);
        assert_eq!(reply["workspace"]["id"], "local");
    }
    assert_eq!(fixture.reads.lock().unwrap().len(), 2);
    assert_eq!(fixture.broker.lock().unwrap().attempts, 1);
    assert_eq!(fixture.subscriptions()[&socket.id].workspace_id, "local");
}

#[tokio::test]
async fn leg_free_workspace_attach_and_snapshot_use_the_native_read_port() {
    let fixture = Arc::new(Fixture::default());
    let context = read_context(WorkspaceRead::new(fixture.clone()));
    let (mut door, authorization) = crate::terminal_family_ws::terminal_leg_free(context).await;
    let mut socket = door
        .open_leg_free(&[("authorization", &authorization)])
        .await;
    let welcome: Value =
        serde_json::from_str(&socket.text("workspace socket welcome").await).unwrap();
    assert_eq!(welcome["type"], "connection_established");
    for kind in READ_TYPES {
        socket
            .send(Message::text(
                request(kind, kind, Some("local")).to_string(),
            ))
            .await;
        let reply: Value = serde_json::from_str(&socket.text(kind).await).unwrap();
        assert_eq!(reply["type"], "workspace_snapshot", "{kind}: {reply}");
        assert_eq!(reply["request_id"], kind, "{reply}");
        assert_eq!(reply["workspace"]["id"], "local", "{reply}");
    }
    assert_eq!(fixture.reads.lock().unwrap().len(), 2);
    assert_eq!(fixture.broker.lock().unwrap().attempts, 1);
    let subscriptions = fixture.subscriptions();
    assert_eq!(subscriptions.len(), 1);
    assert_eq!(subscriptions.values().next().unwrap().workspace_id, "local");
    door.assert_no_leg("workspace reads");
    door.shutdown(1).await;
}

async fn assert_confined_read(
    kind: &'static str,
) -> HashMap<WsConnectionId, WorkspaceSubscription> {
    let fixture = Arc::new(Fixture::default());
    let context = read_context(WorkspaceRead::new(fixture.clone()));
    let handler = context
        .extension::<WorkspaceRead>()
        .expect("workspace read fixture is bound");
    let table = routes(RouteBackend::Native, context);
    let (socket, mut frames) = fixture.connect(1, true);
    for workspace in ["foreign", "mixed", "orphan"] {
        dispatch_read(
            &table,
            &socket,
            kind,
            request(kind, workspace, Some(workspace)),
        )
        .await;
        let reply = next(&mut frames).await;
        assert_eq!(reply["type"], "workspace_error");
        assert_eq!(reply["request_id"], workspace);
        assert_eq!(
            reply["code"], "not_found",
            "{workspace} must be opaque to this project"
        );
        assert!(fixture.subscriptions().is_empty());
    }
    let mut mismatch = request(kind, "project-mismatch", Some("local"));
    mismatch["project_id"] = json!(OTHER);
    dispatch_read(&table, &socket, kind, mismatch).await;
    assert_eq!(next(&mut frames).await["code"], "not_found");
    assert_eq!(
        fixture.reads.lock().unwrap().len(),
        3,
        "mismatched selector never reads rows"
    );
    assert_eq!(fixture.broker.lock().unwrap().attempts, 0);

    dispatch_read(
        &table,
        &socket,
        kind,
        request(kind, "admitted", Some("local")),
    )
    .await;
    let reply = next(&mut frames).await;
    assert_eq!(reply["type"], "workspace_snapshot");
    assert_eq!(reply["workspace"]["id"], "local");
    assert_eq!(reply["tabs"][0]["project_id"], PROJECT);
    assert!(
        fixture
            .reads
            .lock()
            .unwrap()
            .iter()
            .all(|read| !read.sweep_dead_panes)
    );
    if kind == "workspace_snapshot" {
        return fixture.subscriptions();
    }
    for (workspace, scope, label) in [
        ("local", WorkspaceEventScope::Project(OTHER), "foreign"),
        ("local", WorkspaceEventScope::Ambiguous, "ambiguous"),
        ("foreign", WorkspaceEventScope::Global, "other-workspace"),
        ("local", WorkspaceEventScope::Project(PROJECT), "own"),
        ("local", WorkspaceEventScope::Global, "global"),
    ] {
        handler
            .publish(
                workspace,
                scope,
                json!({"type":"workspace_event","label":label}),
            )
            .await;
    }
    assert_eq!(next(&mut frames).await["label"], "own");
    assert_eq!(next(&mut frames).await["label"], "global");
    assert!(frames.try_recv().is_err());
    fixture.subscriptions()
}

#[tokio::test]
async fn workspace_confined_attach_refuses_foreign_or_mixed_workspace() {
    let subscriptions = assert_confined_read("workspace_attach").await;
    assert_eq!(subscriptions.len(), 1);
    assert_eq!(
        subscriptions[&WsConnectionId::new(1)].project_id.as_deref(),
        Some(PROJECT)
    );
}

#[tokio::test]
async fn workspace_confined_snapshot_refuses_foreign_or_mixed_workspace() {
    let subscriptions = assert_confined_read("workspace_snapshot").await;
    assert!(subscriptions.is_empty());
}

#[tokio::test]
async fn workspace_confined_missing_selector_uses_signed_project_default() {
    let fixture = Arc::new(Fixture::default());
    let table = routes(
        RouteBackend::Native,
        read_context(WorkspaceRead::new(fixture.clone())),
    );
    let (scoped, mut scoped_frames) = fixture.connect(1, true);
    let (operator, mut operator_frames) = fixture.connect(2, false);
    for kind in ["workspace_snapshot", "workspace_attach"] {
        let selection = request(kind, kind, None);
        dispatch_read(&table, &scoped, kind, selection.clone()).await;
        assert_eq!(
            next(&mut scoped_frames).await["workspace"]["id"],
            "project-default"
        );
        dispatch_read(&table, &operator, kind, selection).await;
        assert_eq!(
            next(&mut operator_frames).await["workspace"]["id"],
            "node-default"
        );
    }
    let reads = fixture.reads.lock().unwrap();
    assert_eq!(reads.len(), 4);
    for (scoped, operator) in reads.iter().zip(reads.iter().skip(1)).step_by(2) {
        assert_eq!(scoped.project_id.as_deref(), Some(PROJECT));
        assert!(!scoped.sweep_dead_panes);
        assert_eq!(operator.project_id, None);
        assert!(operator.sweep_dead_panes);
    }
    let subscribers = fixture.subscriptions();
    assert_eq!(subscribers[&scoped.id].workspace_id, "project-default");
    assert_eq!(subscribers[&operator.id].workspace_id, "node-default");
}

#[tokio::test]
async fn workspace_attach_broker_refusal_returns_terminal_failed() {
    let fixture = Arc::new(Fixture {
        refuse_registration: true,
        ..Fixture::default()
    });
    let table = routes(
        RouteBackend::Native,
        read_context(WorkspaceRead::new(fixture.clone())),
    );
    let (socket, mut frames) = fixture.connect(1, false);
    dispatch_read(
        &table,
        &socket,
        "workspace_attach",
        request("workspace_attach", "refused", Some("local")),
    )
    .await;
    assert_eq!(
        next(&mut frames).await,
        json!({"type":"workspace_error","request_id":"refused","code":"terminal_failed","reason":"Workspace subscription unavailable"})
    );
    assert_eq!(fixture.reads.lock().unwrap().len(), 1);
    assert_eq!(fixture.broker.lock().unwrap().attempts, 1);
    assert!(fixture.subscriptions().is_empty());
    assert!(
        frames.try_recv().is_err(),
        "no success snapshot follows a refusal"
    );
}

#[tokio::test]
async fn workspace_attach_fences_subscription_rows_and_seq() {
    let fixture = Arc::new(Fixture {
        pause_reads: Some(Semaphore::new(0)),
        ..Fixture::default()
    });
    let handler = WorkspaceRead::new(fixture.clone());
    let (first, mut first_frames) = fixture.connect(1, true);
    let (second, mut second_frames) = fixture.connect(2, true);
    let (canceled, mut canceled_frames) = fixture.connect(3, true);
    let (late, mut late_frames) = fixture.connect(4, true);
    let first_request = request("workspace_attach", "first", Some("local"));
    let second_request = request("workspace_attach", "second", Some("local"));
    let canceled_request = request("workspace_attach", "canceled", Some("local"));
    let mut first_call = Box::pin(handler.handle(&first, &first_request));
    let mut second_call = Box::pin(handler.handle(&second, &second_request));
    let mut canceled_call = Box::pin(handler.handle(&canceled, &canceled_request));
    let event = json!({"type":"workspace_event","workspace_id":"local","seq":8});
    let mut delta = Box::pin(handler.publish(
        "local",
        WorkspaceEventScope::Project(PROJECT),
        event.clone(),
    ));
    let mut context = Context::from_waker(Waker::noop());
    assert!(
        canceled_call.as_mut().poll(&mut context).is_pending(),
        "attach must wait for its fenced snapshot"
    );
    assert!(second_call.as_mut().poll(&mut context).is_pending());
    assert!(first_call.as_mut().poll(&mut context).is_pending());
    drop(canceled_call);
    assert!(
        delta.as_mut().poll(&mut context).is_pending(),
        "a queued delta must wait for the attach fence"
    );
    tokio::time::timeout(Duration::from_secs(3), fixture.read_started.notified())
        .await
        .unwrap();
    assert!(fixture.subscriptions().is_empty());
    assert_eq!(
        fixture.reads.lock().unwrap().len(),
        1,
        "waiters share one in-flight read"
    );
    fixture.pause_reads.as_ref().unwrap().add_permits(1);
    let (first_result, second_result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(first_call, second_call, delta)
    })
    .await
    .unwrap();
    first_result.unwrap();
    second_result.unwrap();
    for (frames, id) in [(&mut first_frames, "first"), (&mut second_frames, "second")] {
        let snapshot = next(frames).await;
        assert_eq!(snapshot["type"], "workspace_snapshot");
        assert_eq!(snapshot["request_id"], id);
        assert_eq!(
            snapshot["snapshot"],
            json!({"epoch":"fixture-epoch","seq":7})
        );
        assert_eq!(next(frames).await, event);
    }
    assert!(!fixture.subscriptions().contains_key(&canceled.id));
    assert!(canceled_frames.try_recv().is_err());
    fixture.pause_reads.as_ref().unwrap().add_permits(1);
    handler
        .handle(&late, &request("workspace_attach", "late", Some("local")))
        .await
        .unwrap();
    assert_eq!(next(&mut late_frames).await["request_id"], "late");
    assert_eq!(
        fixture.reads.lock().unwrap().len(),
        2,
        "late attach must read fresh rows"
    );
    assert!(late_frames.try_recv().is_err());
}
