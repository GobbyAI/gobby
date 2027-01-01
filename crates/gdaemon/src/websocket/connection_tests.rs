//! Controlled socket writes and callback scheduling for the shared connection lifetime.

use std::future::{Future, pending, poll_fn};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::Poll;
use std::time::Duration;

use futures_util::{poll, sink};
use gobby_core::admission::Caller;
use gobby_core::family::websocket::{
    WsClaim, WsClaimPort, WsConnection, WsDisconnectPhase, WsDisconnectReason, WsFrame,
    WsHandlerError, WsLifecyclePort, WsSchedule, WsSendRefused,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;
use tokio::time::{advance, timeout};
use tokio_tungstenite::tungstenite::Message;

use super::broker::{BroadcastBroker, ConnectionId};
use super::connection::{Connection, ConnectionRuntime};
use super::scheduler::{DURABLE_STOP_TIMEOUT, Scheduler};
use super::subscriptions::EntryMode;

async fn step<T>(future: impl Future<Output = T>, expected: &str) -> T {
    timeout(DURABLE_STOP_TIMEOUT, future).await.expect(expected)
}

fn queued(key: &str) -> WsSchedule {
    WsSchedule::OffLoop {
        chain_key: key.to_owned(),
    }
}

fn durable(key: &str) -> WsSchedule {
    WsSchedule::Durable {
        chain_key: key.to_owned(),
    }
}

type Write = (Message, oneshot::Sender<()>);

struct Socket {
    broker: BroadcastBroker,
    connection: Connection,
    writes: mpsc::UnboundedReceiver<Write>,
    writer_done: oneshot::Receiver<()>,
}

fn socket(runtime: Arc<ConnectionRuntime>, lifecycle: Vec<Arc<dyn WsLifecyclePort>>) -> Socket {
    let broker = BroadcastBroker::default();
    let (write, writes) = mpsc::unbounded_channel::<Write>();
    let (done, writer_done) = oneshot::channel();
    let sink = sink::unfold(write, |write, frame| async move {
        let (permit, sent) = oneshot::channel();
        write.send((frame, permit)).map_err(|_| ())?;
        sent.await.map_err(|_| ())?;
        Ok::<_, ()>(write)
    });
    let registration = broker
        .register_greeting(
            ConnectionId::new(1),
            EntryMode::Browser,
            false,
            sink,
            || {
                let _ = done.send(());
            },
        )
        .expect("register test socket");
    let connection = Connection::new(
        runtime,
        broker.clone(),
        registration,
        Caller::ApiKey {
            user_id: "fixture-user".into(),
            machine_id: "fixture-machine".into(),
            key_id: "fixture-key".into(),
        },
        lifecycle,
        64 * 1024,
    )
    .expect("running runtime accepts the socket");
    Socket {
        broker,
        connection,
        writes,
        writer_done,
    }
}

#[tokio::test(start_paused = true)]
async fn read_loop_waits_for_inline_handler() {
    let runtime = ConnectionRuntime::default();
    let mut work = runtime.scheduler();
    let reads = AtomicUsize::new(0);
    let (started, mut running) = oneshot::channel();
    let (release, gate) = oneshot::channel();
    let mut read_loop = pin!(async {
        let mut gate = Some((started, gate));
        while poll_fn(|_| {
            let count = reads.load(Ordering::Relaxed);
            if count < 2 {
                reads.store(count + 1, Ordering::Relaxed);
            }
            Poll::Ready(count < 2)
        })
        .await
        {
            let gated = gate.take();
            work.dispatch(WsSchedule::OnLoop, async move {
                if let Some((started, gate)) = gated {
                    started.send(()).expect("record inline start");
                    gate.await.expect("release inline handler");
                }
            })
            .await;
        }
    });
    assert!(
        poll!(&mut read_loop).is_pending(),
        "the read loop must wait for the inline handler"
    );
    assert_eq!(running.try_recv(), Ok(()));
    assert_eq!(reads.load(Ordering::Relaxed), 1);
    release.send(()).expect("release callback");
    step(read_loop, "the read loop resumes").await;
    assert_eq!(reads.load(Ordering::Relaxed), 2);
}

struct ClaimPort {
    claim: &'static [WsClaim],
    events: mpsc::UnboundedSender<&'static str>,
    gate: Option<tokio::sync::Mutex<oneshot::Receiver<()>>>,
}

impl WsClaimPort for ClaimPort {
    fn claims(&self) -> &'static [WsClaim] {
        self.claim
    }

    fn handle<'a>(
        &'a self,
        _connection: &'a WsConnection,
        message_type: &'static str,
        _frame: Value,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            self.events
                .send(message_type)
                .expect("record callback start");
            if let Some(gate) = &self.gate {
                (&mut *gate.lock().await)
                    .await
                    .expect("release first callback");
            }
            Ok(())
        })
    }
}

async fn dispatch_claim(
    scheduler: &mut Scheduler,
    context: &Arc<WsConnection>,
    port: ClaimPort,
) -> Option<AbortHandle> {
    let claim = &port.claims()[0];
    let frame = json!({"type":claim.message_type});
    let context = Arc::clone(context);
    scheduler
        .dispatch((claim.schedule)(&frame), async move {
            port.handle(&context, claim.message_type, frame)
                .await
                .expect("fixture claim succeeds");
        })
        .await
}

#[tokio::test(start_paused = true)]
async fn off_loop_orders_same_key_and_runs_distinct_keys() {
    let runtime = Arc::new(ConnectionRuntime::default());
    let fixture = socket(runtime.clone(), vec![]);
    let context = fixture.connection.context();
    let mut scheduler = runtime.scheduler();
    let (events, mut replies) = mpsc::unbounded_channel();
    let (release, gate) = oneshot::channel();
    let first = ClaimPort {
        claim: &[WsClaim {
            message_type: "first_owner",
            schedule: |_| queued("a"),
        }],
        events: events.clone(),
        gate: Some(tokio::sync::Mutex::new(gate)),
    };
    let second = ClaimPort {
        claim: &[WsClaim {
            message_type: "second_owner",
            schedule: |_| queued("a"),
        }],
        events: events.clone(),
        gate: None,
    };
    let other = ClaimPort {
        claim: &[WsClaim {
            message_type: "other_key",
            schedule: |_| queued("b"),
        }],
        events,
        gate: None,
    };
    dispatch_claim(&mut scheduler, context, first).await;
    assert_eq!(
        step(replies.recv(), "the first off-loop callback starts").await,
        Some("first_owner")
    );
    dispatch_claim(&mut scheduler, context, second).await;
    dispatch_claim(&mut scheduler, context, other).await;
    assert_eq!(
        step(replies.recv(), "the other key can finish").await,
        Some("other_key")
    );
    assert!(replies.try_recv().is_err());
    release.send(()).expect("release first key");
    assert_eq!(
        step(replies.recv(), "the second owner follows the first").await,
        Some("second_owner")
    );
    scheduler.cancel().await;
}

#[tokio::test(start_paused = true)]
async fn durable_predecessor_fences_waiter_and_survives_close() {
    let runtime = Arc::new(ConnectionRuntime::default());
    let Socket {
        connection,
        writes,
        writer_done,
        ..
    } = socket(runtime.clone(), vec![]);
    let sender = Arc::clone(&connection.context().sender);
    let (peer_end, peer_closed) = oneshot::channel();
    let (first_started, started) = oneshot::channel();
    let (complete_first, release) = oneshot::channel();
    let (queued_last, admitted) = oneshot::channel();
    let (events, mut replies) = mpsc::unbounded_channel();
    let (late_reply, result) = oneshot::channel();
    let first_events = events.clone();

    let run =
        tokio::spawn(
            connection.run(WsFrame::Text("welcome".into()), writer_done, |scheduler| {
                Box::pin(async move {
                    scheduler
                        .dispatch(durable("a"), async move {
                            first_started.send(()).expect("record durable start");
                            release.await.expect("release durable predecessor");
                            first_events.send("first mutation").expect("first mutation");
                            let receipt = sender.send(WsFrame::Text("late".into())).await;
                            late_reply.send(receipt).expect("record late reply");
                        })
                        .await;
                    started.await.expect("durable starts before its dependents");
                    let skipped_events = events.clone();
                    let skipped = scheduler
                        .dispatch(queued("a"), async move {
                            skipped_events
                                .send("cancelled task ran")
                                .expect("record unexpected work");
                        })
                        .await
                        .expect("cancellable waiter is scheduled");
                    skipped.abort();
                    scheduler
                        .dispatch(durable("a"), async move {
                            events.send("last mutation").expect("last mutation");
                        })
                        .await;
                    queued_last
                        .send(())
                        .expect("record last mutation enrollment");
                    let _ = peer_closed.await;
                })
            }),
        );
    let mut writes = writes;
    let (_, permit) = step(writes.recv(), "welcome queued")
        .await
        .expect("welcome write");
    permit.send(()).expect("write welcome");
    step(admitted, "both durable callbacks enrolled")
        .await
        .expect("admission");
    peer_end.send(()).expect("close peer");
    step(run, "socket cleanup joins cancellable work")
        .await
        .expect("socket runner");
    assert!(
        replies.try_recv().is_err(),
        "last durable work cannot bypass its predecessor"
    );
    complete_first
        .send(())
        .expect("durable predecessor survives socket close");
    assert_eq!(
        step(result, "late reply settles").await,
        Ok(Err(WsSendRefused))
    );
    assert_eq!(
        step(replies.recv(), "first durable mutation").await,
        Some("first mutation")
    );
    assert_eq!(
        step(replies.recv(), "last durable mutation").await,
        Some("last mutation")
    );
    assert!(writes.try_recv().is_err());
}

#[derive(Debug, Eq, PartialEq)]
enum Event {
    Connected(&'static str),
    Disconnected(&'static str, WsDisconnectReason),
    MetadataRead(bool),
}

struct Hook {
    name: &'static str,
    phase: WsDisconnectPhase,
    events: mpsc::UnboundedSender<Event>,
    metadata: Arc<AtomicBool>,
}

impl WsLifecyclePort for Hook {
    fn connected<'a>(&'a self, _: &'a WsConnection) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async {
            self.events
                .send(Event::Connected(self.name))
                .expect("record connect");
            Ok(())
        })
    }

    fn disconnect_phase(&self) -> WsDisconnectPhase {
        self.phase
    }

    fn disconnected<'a>(
        &'a self,
        _: &'a WsConnection,
        reason: WsDisconnectReason,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            self.events
                .send(Event::Disconnected(self.name, reason))
                .expect("record disconnect");
            match self.name {
                "consumer" => {
                    self.events
                        .send(Event::MetadataRead(self.metadata.load(Ordering::Relaxed)))
                        .expect("record metadata lookup");
                }
                "owner" => self.metadata.store(false, Ordering::Relaxed),
                "attachment" => return Err(WsHandlerError),
                _ => {}
            }
            Ok(())
        })
    }
}

fn hook(
    name: &'static str,
    phase: WsDisconnectPhase,
    events: &mpsc::UnboundedSender<Event>,
    metadata: &Arc<AtomicBool>,
) -> Arc<dyn WsLifecyclePort> {
    Arc::new(Hook {
        name,
        phase,
        events: events.clone(),
        metadata: metadata.clone(),
    })
}

#[tokio::test(start_paused = true)]
async fn welcome_write_controls_connect_and_disconnect() {
    let runtime = Arc::new(ConnectionRuntime::default());
    let (events, mut observed) = mpsc::unbounded_channel();
    let metadata = Arc::new(AtomicBool::new(true));
    let ports = vec![
        hook("consumer", WsDisconnectPhase::Session, &events, &metadata),
        hook("owner", WsDisconnectPhase::Session, &events, &metadata),
        hook(
            "attachment",
            WsDisconnectPhase::Attachment,
            &events,
            &metadata,
        ),
    ];
    let Socket {
        broker,
        connection,
        mut writes,
        writer_done,
        ..
    } = socket(runtime.clone(), ports);
    let early = json!({"type": "fixture_event"});
    broker.publish(
        &early,
        &super::broker::Batch::new(vec![early.to_string()]).expect("bounded fixture batch"),
    );
    let (peer_end, peer_closed) = oneshot::channel();
    let sender = Arc::clone(&connection.context().sender);
    let run = tokio::spawn(
        connection.run(WsFrame::Text("welcome".into()), writer_done, |_| {
            Box::pin(async move {
                let _ = peer_closed.await;
            })
        }),
    );
    let (first, permit) = step(writes.recv(), "welcome is queued")
        .await
        .expect("welcome write");
    assert_eq!(first, Message::text("welcome"));
    assert!(
        observed.try_recv().is_err(),
        "enqueue does not trigger connect hooks"
    );
    permit.send(()).expect("write welcome");
    for name in ["consumer", "owner", "attachment"] {
        assert_eq!(
            step(observed.recv(), "connect runs after welcome").await,
            Some(Event::Connected(name))
        );
    }

    drop(sender.send(WsFrame::Text("writer failure".into())));
    let (_, failed_write) = step(writes.recv(), "write failure pending")
        .await
        .expect("failed write");
    drop(failed_write);
    let _ = peer_end.send(());
    step(run, "the close race finishes")
        .await
        .expect("socket runner");
    for event in [
        Event::Disconnected("attachment", WsDisconnectReason::SocketClose),
        Event::Disconnected("consumer", WsDisconnectReason::SocketClose),
        Event::MetadataRead(true),
        Event::Disconnected("owner", WsDisconnectReason::SocketClose),
    ] {
        assert_eq!(observed.try_recv(), Ok(event));
    }
    assert!(observed.try_recv().is_err());

    let ports = vec![hook(
        "welcome failure",
        WsDisconnectPhase::Session,
        &events,
        &metadata,
    )];
    let Socket {
        connection,
        mut writes,
        writer_done,
        ..
    } = socket(runtime, ports);
    let run = tokio::spawn(
        connection.run(WsFrame::Text("welcome".into()), writer_done, |_| {
            Box::pin(pending())
        }),
    );
    let (_, failure) = step(writes.recv(), "welcome enters the writer")
        .await
        .expect("welcome write");
    drop(failure);
    step(run, "failed welcome is finalized")
        .await
        .expect("socket runner");
    assert_eq!(
        observed.try_recv(),
        Ok(Event::Disconnected(
            "welcome failure",
            WsDisconnectReason::SocketClose
        ))
    );
    assert!(observed.try_recv().is_err());
}

struct Finished(Option<oneshot::Sender<()>>);

impl Drop for Finished {
    fn drop(&mut self) {
        if let Some(finished) = self.0.take() {
            let _ = finished.send(());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_drains_durable_work_under_python_stop_bound() {
    let runtime = Arc::new(ConnectionRuntime::default());
    let (events, mut observed) = mpsc::unbounded_channel();
    let metadata = Arc::new(AtomicBool::new(true));
    let ports = vec![hook(
        "shutdown",
        WsDisconnectPhase::Session,
        &events,
        &metadata,
    )];
    let Socket {
        connection,
        mut writes,
        writer_done,
        ..
    } = socket(runtime.clone(), ports);
    let (ready, started) = oneshot::channel();
    let (dropped, mut finished) = oneshot::channel();
    let (release, hold) = oneshot::channel();
    let (drained, mut completed) = oneshot::channel();
    let run =
        tokio::spawn(
            connection.run(WsFrame::Text("welcome".into()), writer_done, |scheduler| {
                Box::pin(async move {
                    scheduler
                        .dispatch(durable("finish"), async move {
                            hold.await.expect("release drainable work");
                            drained.send(()).expect("record graceful completion");
                        })
                        .await;
                    scheduler
                        .dispatch(durable("never"), async move {
                            let _finished = Finished(Some(dropped));
                            ready.send(()).expect("record outstanding durable callback");
                            pending::<()>().await;
                        })
                        .await;
                    pending().await
                })
            }),
        );
    let (_, permit) = step(writes.recv(), "welcome queues")
        .await
        .expect("welcome write");
    permit.send(()).expect("write welcome");
    assert_eq!(
        step(observed.recv(), "connection initialized").await,
        Some(Event::Connected("shutdown"))
    );
    step(started, "durable callback starts")
        .await
        .expect("durable callback running");

    let deactivated = AtomicBool::new(false);
    let mut shutdown = pin!(runtime.shutdown(async { deactivated.store(true, Ordering::Relaxed) }));
    assert!(poll!(&mut shutdown).is_pending());
    let (last, permit) = step(writes.recv(), "shutdown queues a close")
        .await
        .expect("close write");
    assert!(deactivated.load(Ordering::Relaxed));
    let Message::Close(Some(last)) = last else {
        panic!("expected a close frame");
    };
    assert_eq!(u16::from(last.code), 1001);
    permit.send(()).expect("write shutdown close");
    assert_eq!(
        step(observed.recv(), "shutdown disconnect before durable drain").await,
        Some(Event::Disconnected(
            "shutdown",
            WsDisconnectReason::DaemonShutdown
        )),
    );
    assert!(poll!(&mut shutdown).is_pending());
    release.send(()).expect("started work survives until drain");
    step(&mut completed, "graceful durable work completes")
        .await
        .expect("durable completion");
    let tick = Duration::from_millis(1);
    advance(DURABLE_STOP_TIMEOUT - tick).await;
    assert!(poll!(&mut shutdown).is_pending());
    assert!(finished.try_recv().is_err());
    advance(tick).await;
    step(shutdown, "remaining durable work is cancelled and joined").await;
    assert_eq!(finished.try_recv(), Ok(()));
    step(run, "socket task exits").await.expect("socket runner");
}

#[tokio::test(start_paused = true)]
async fn shutdown_reason_follows_active_shutdown_during_peer_close() {
    let runtime = Arc::new(ConnectionRuntime::default());
    let (events, mut observed) = mpsc::unbounded_channel();
    let metadata = Arc::new(AtomicBool::new(true));
    let ports = vec![hook(
        "racing peer",
        WsDisconnectPhase::Session,
        &events,
        &metadata,
    )];
    let Socket {
        broker,
        connection,
        mut writes,
        writer_done,
    } = socket(runtime.clone(), ports);
    let (peer_end, peer_closed) = oneshot::channel();
    let run = tokio::spawn(
        connection.run(WsFrame::Text("welcome".into()), writer_done, |_| {
            Box::pin(async move {
                let _ = peer_closed.await;
            })
        }),
    );
    let (_, permit) = step(writes.recv(), "welcome queues")
        .await
        .expect("welcome write");
    permit.send(()).expect("write welcome");
    assert_eq!(
        step(observed.recv(), "connection initialized").await,
        Some(Event::Connected("racing peer"))
    );

    let (deactivated, release) = oneshot::channel();
    let mut shutdown =
        pin!(runtime.shutdown(async { release.await.expect("finish deactivation") }));
    assert!(poll!(&mut shutdown).is_pending());
    peer_end.send(()).expect("peer closes first");
    assert!(
        step(writes.recv(), "peer close retires the socket")
            .await
            .is_none()
    );
    assert_eq!(broker.connection_count(), 0);
    assert!(
        observed.try_recv().is_err(),
        "disconnect hooks wait for deactivation"
    );
    deactivated.send(()).expect("allow shutdown hooks");
    step(shutdown, "shutdown joins the racing peer").await;
    step(run, "peer cleanup completed")
        .await
        .expect("socket runner");
    assert_eq!(
        observed.try_recv(),
        Ok(Event::Disconnected(
            "racing peer",
            WsDisconnectReason::DaemonShutdown
        ))
    );
}

mod leg_free {
    use super::*;
    use crate::lifecycle::backend::BackendStatus;
    #[cfg(unix)]
    use crate::lifecycle::{
        backend::{BackendConfig, BackendSupervisor},
        pid_file::{Role as PidRole, claim_pid_file},
        stop::{
            budget::{T4_SERVICES, TEARDOWN_END},
            control::{StopIntent, StopRequest},
        },
        worker_handshake::RunnerMode,
    };
    use crate::pipeline_host::events::PipelineEventHost;
    #[cfg(unix)]
    use crate::state_services::{
        end_services,
        tests::{assert_at_t4, hanging_retention, host_binary, running_host, services},
    };
    use crate::websocket::broker::Batch;
    use crate::websocket::registry::WsRegistry;
    use crate::websocket::transport::{NativeWs, Op, SHUTDOWN, Settings, Site};
    use futures_util::{SinkExt, StreamExt};
    use gobby_core::admission::{AgentClaims, Confinement};
    use gobby_core::family::websocket::WsFamilyPorts;
    use gobby_pipelines::executor::PipelineEvents;
    use gobby_terminals::write_api::TokenSlot;
    use tokio::io::{AsyncReadExt, DuplexStream, duplex};
    use tokio::net::TcpListener;
    use tokio::sync::{Notify, watch};
    use tokio::task::JoinHandle;
    #[cfg(unix)]
    use tokio::time::Instant;
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::protocol::{Role, frame::coding::CloseCode};
    use uuid::Uuid;

    const TOKEN: &str = "fixture-worker-token";
    const GENERATION: &str = "fixture-generation";
    const MAX_MESSAGE: usize = 1024;
    const PING_INTERVAL: Duration = Duration::from_secs(30);
    const PING_TIMEOUT: Duration = Duration::from_secs(10);

    type Client = WebSocketStream<DuplexStream>;

    fn settings() -> Settings {
        serde_json::from_value(json!({
            "max_message_size": MAX_MESSAGE,
            "ping_interval": PING_INTERVAL.as_secs(),
            "ping_timeout": PING_TIMEOUT.as_secs(),
        }))
        .expect("valid WebSocket settings")
    }

    fn transport(backend: std::net::SocketAddr, slot: Option<TokenSlot>) -> NativeWs {
        NativeWs::new(
            BroadcastBroker::default(),
            "fixture-secret".into(),
            slot,
            backend,
        )
    }

    fn unbound() -> NativeWs {
        transport(([127, 0, 0, 1], 1).into(), None)
    }

    async fn pair() -> (Client, DuplexStream) {
        let (client, server) = duplex(4096);
        (
            WebSocketStream::from_raw_socket(client, Role::Client, None).await,
            server,
        )
    }

    fn api_key() -> Caller {
        Caller::ApiKey {
            user_id: "fixture-user".into(),
            machine_id: "fixture-machine".into(),
            key_id: "fixture-key".into(),
        }
    }

    fn drive(native: &NativeWs, io: DuplexStream, ports: WsFamilyPorts) -> JoinHandle<()> {
        drive_as(native, io, ports, api_key(), EntryMode::Browser)
    }

    fn drive_as(
        native: &NativeWs,
        io: DuplexStream,
        ports: WsFamilyPorts,
        caller: Caller,
        entry: EntryMode,
    ) -> JoinHandle<()> {
        let native = native.clone();
        tokio::spawn(async move {
            native
                .serve_leg_free(
                    io,
                    settings(),
                    Arc::new(WsRegistry::new([("test-owner", ports)])),
                    caller,
                    entry,
                    None,
                )
                .await;
        })
    }

    /// Python selects by subscription only, so every caller it lets in hears the whole event.
    #[tokio::test]
    async fn leg_free_socket_of_every_caller_hears_message_events() {
        let agent = Caller::Agent(AgentClaims {
            kind: "session".into(),
            session_id: "fixture-session".into(),
            project_id: "fixture-project".into(),
            machine_id: "fixture-machine".into(),
            agent_run_id: None,
            managed_execution_id: None,
            iat: 0,
            exp: i64::MAX,
        });
        let login = Caller::Browser {
            user_id: "fixture-user".into(),
        };
        let confined = Caller::BrowserConfined(Confinement {
            user_id: "fixture-user".into(),
            project_id: "fixture-project".into(),
            session_id: None,
            run_id: None,
            expires_at: i64::MAX,
        });
        let event = json!({
            "type": "communications_event",
            "event": "comms.message_received",
            "message": {"content": "synthetic text"},
        });
        for (name, caller) in [
            ("api key", api_key()),
            ("login", login),
            ("agent", agent),
            ("confined browser", confined),
        ] {
            let broker = BroadcastBroker::default();
            let native = NativeWs::new(
                broker.clone(),
                "fixture-secret".into(),
                None,
                ([127, 0, 0, 1], 1).into(),
            );
            let is_confined = matches!(caller, Caller::BrowserConfined(_));
            let (mut client, io) = pair().await;
            let _socket = drive_as(
                &native,
                io,
                WsFamilyPorts::default(),
                caller,
                EntryMode::Browser,
            );
            welcome(&mut client).await;
            if is_confined {
                // A confined socket hears only what the server subscribes it to.
                broker.add_subscriptions(
                    ConnectionId::new(1),
                    vec!["communications_event:type=communications_event".into()],
                );
            }
            let batch = Batch::new(vec![event.to_string()]).expect("bounded batch");
            broker.publish(&event, &batch);
            assert_eq!(read_json(&mut client).await, event, "{name}");
        }
    }

    #[tokio::test]
    async fn leg_free_message_events_need_a_subscription() {
        let broker = BroadcastBroker::default();
        let native = NativeWs::new(
            broker.clone(),
            "fixture-secret".into(),
            None,
            ([127, 0, 0, 1], 1).into(),
        );
        let (mut client, io) = pair().await;
        let _socket = drive_as(
            &native,
            io,
            WsFamilyPorts::default(),
            api_key(),
            EntryMode::Direct,
        );
        welcome(&mut client).await;
        let changed = json!({"type": "communications_event"});
        let batch = Batch::new(vec![changed.to_string()]).expect("bounded batch");
        broker.publish(&changed, &batch);
        send(
            &mut client,
            Message::text(r#"{"type":"subscribe","events":["communications_event"]}"#),
        )
        .await;
        assert_eq!(
            read_json(&mut client).await,
            json!({"type": "subscribe_success", "events": ["communications_event"]})
        );
        broker.publish(&changed, &batch);
        assert_eq!(read_json(&mut client).await, changed);
    }

    async fn pipeline_socket(
        native: &NativeWs,
        caller: Caller,
        entry: EntryMode,
    ) -> (Client, JoinHandle<()>) {
        let (mut client, io) = pair().await;
        let socket = drive_as(native, io, WsFamilyPorts::default(), caller, entry);
        welcome(&mut client).await;
        (client, socket)
    }

    async fn emit_pipeline_frame(host: &PipelineEventHost, expected: &Value) {
        let mut payload = expected.as_object().expect("pipeline frame object").clone();
        for key in ["type", "event", "execution_id", "timestamp"] {
            payload.remove(key);
        }
        host.emit(
            expected["event"].as_str().expect("pipeline event name"),
            Uuid::parse_str(expected["execution_id"].as_str().expect("execution id"))
                .expect("valid execution UUID"),
            payload,
        )
        .await
        .expect("publish pipeline frame");
    }

    async fn read_pipeline_frame(client: &mut Client) -> Value {
        let mut frame = read_json(client).await;
        let timestamp =
            chrono::DateTime::parse_from_rfc3339(frame["timestamp"].as_str().expect("timestamp"))
                .expect("timestamp is RFC 3339");
        assert_eq!(timestamp.offset().local_minus_utc(), 0);
        frame["timestamp"] = json!("UTC");
        frame
    }

    #[tokio::test]
    async fn ordinary_pipeline_subscribers_receive_python_frames_across_projects() {
        let broker = BroadcastBroker::default();
        let native = NativeWs::new(
            broker.clone(),
            TOKEN.into(),
            None,
            ([127, 0, 0, 1], 1).into(),
        );
        let (mut browser, _browser) = pipeline_socket(
            &native,
            Caller::Browser {
                user_id: "fixture-user".into(),
            },
            EntryMode::Browser,
        )
        .await;
        let (mut key_client, _key_socket) =
            pipeline_socket(&native, api_key(), EntryMode::Direct).await;
        let host = PipelineEventHost::new(broker);
        let corpus: Value = serde_json::from_str(include_str!(
            "../../../../tests/contracts/pipeline_execution/webhooks.json"
        ))
        .expect("recorded Python pipeline frames");
        let frames = corpus["events"].as_array().expect("recorded events");

        // Before subscription both verified connections stay quiet and responsive.
        emit_pipeline_frame(&host, &frames[0]).await;
        pong(&mut browser).await;
        pong(&mut key_client).await;
        for (client, subscription) in [(&mut browser, "pipeline_event"), (&mut key_client, "*")] {
            let request = json!({"type": "subscribe", "events": [subscription]});
            send(client, Message::text(request.to_string())).await;
            assert_eq!(
                read_json(client).await,
                json!({"type": "subscribe_success", "events": [subscription]})
            );
        }
        for frame in frames {
            emit_pipeline_frame(&host, frame).await;
            assert_eq!(&read_pipeline_frame(&mut browser).await, frame);
            assert_eq!(&read_pipeline_frame(&mut key_client).await, frame);
        }
        for (execution_id, project) in [(2, "fixture-project"), (3, "another-project")] {
            let frame = json!({
                "type": "pipeline_event", "event": "pipeline_started",
                "execution_id": Uuid::from_u128(execution_id), "timestamp": "UTC",
                "project_id": project,
            });
            emit_pipeline_frame(&host, &frame).await;
            assert_eq!(read_pipeline_frame(&mut browser).await, frame);
            assert_eq!(read_pipeline_frame(&mut key_client).await, frame);
        }
    }

    #[tokio::test]
    async fn confined_pipeline_subscribers_require_a_matching_field() {
        let broker = BroadcastBroker::default();
        let native = NativeWs::new(
            broker.clone(),
            TOKEN.into(),
            None,
            ([127, 0, 0, 1], 1).into(),
        );
        let (mut browser, _browser) = pipeline_socket(
            &native,
            Caller::BrowserConfined(Confinement {
                user_id: "fixture-user".into(),
                project_id: "fixture-project".into(),
                session_id: None,
                run_id: None,
                expires_at: i64::MAX,
            }),
            EntryMode::Browser,
        )
        .await;
        let host = PipelineEventHost::new(broker.clone());
        let execution_id = Uuid::from_u128(1);
        let frame = json!({
            "type": "pipeline_event", "event": "pipeline_started",
            "execution_id": execution_id, "timestamp": "UTC",
        });
        let connection = ConnectionId::new(1);
        broker.add_subscriptions(connection, vec!["pipeline_event".into(), "*".into()]);
        emit_pipeline_frame(&host, &frame).await;
        pong(&mut browser).await;

        broker.add_subscriptions(
            connection,
            vec![format!("pipeline_event:execution_id={execution_id}")],
        );
        let mut other = frame.clone();
        other["execution_id"] = json!(Uuid::from_u128(2));
        emit_pipeline_frame(&host, &other).await;
        emit_pipeline_frame(&host, &frame).await;
        assert_eq!(read_pipeline_frame(&mut browser).await, frame);
    }

    async fn read(client: &mut Client) -> Message {
        step(client.next(), "socket frame arrives")
            .await
            .expect("socket remains open")
            .expect("valid socket frame")
    }

    async fn read_json(client: &mut Client) -> Value {
        let frame = read(client).await;
        serde_json::from_str(frame.to_text().expect("text WebSocket frame"))
            .expect("JSON WebSocket frame")
    }

    async fn welcome(client: &mut Client) {
        let frame = read_json(client).await;
        assert_eq!(frame["type"], "connection_established");
        assert_eq!(frame["latency"], json!(0.0));
        assert_eq!(frame["conversation_ids"], json!([]));
    }

    async fn send(client: &mut Client, frame: Message) {
        step(client.send(frame), "client writes its frame")
            .await
            .expect("client frame sent");
    }

    async fn pong(client: &mut Client) {
        send(client, Message::text(r#"{"type":"ping"}"#)).await;
        assert_eq!(
            read_json(client).await,
            json!({"type": "pong", "latency": 0.0})
        );
    }

    async fn close(client: &mut Client, code: CloseCode, reason: &str) {
        let Message::Close(Some(frame)) = read(client).await else {
            panic!("expected WebSocket close with code and reason");
        };
        assert_eq!(frame.code, code);
        assert_eq!(frame.reason.as_str(), reason);
    }

    fn lifecycle(events: &mpsc::UnboundedSender<Event>) -> WsFamilyPorts {
        WsFamilyPorts {
            lifecycle: Some(hook(
                "observer",
                WsDisconnectPhase::Session,
                events,
                &Arc::default(),
            )),
            ..WsFamilyPorts::default()
        }
    }

    #[tokio::test]
    async fn leg_free_runtime_never_dials_and_outlives_worker() {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("worker listener");
        let slot = TokenSlot::default();
        let lease = slot.install(TOKEN.to_owned());
        let native = transport(listener.local_addr().expect("worker address"), Some(slot));
        native
            .commit_bind(TOKEN, settings(), GENERATION.into())
            .expect("worker bound");
        let (status_tx, status_rx) = watch::channel(BackendStatus::Starting { pid: 1 });
        let watcher = native.clone();
        let watcher =
            tokio::spawn(async move { watcher.retire_on_backend_change(status_rx).await });

        let (mut client, io) = pair().await;
        let socket = drive(&native, io, WsFamilyPorts::default());
        welcome(&mut client).await;
        pong(&mut client).await;
        assert!(
            poll!(pin!(listener.accept())).is_pending(),
            "driver opened a worker leg"
        );

        let mut checked = native.hold_next(Site::BackendChecked);
        drop(lease);
        drop(listener);
        status_tx
            .send(BackendStatus::Starting { pid: 2 })
            .expect("worker status changed");
        step(checked.arrived(), "worker binding retired").await;
        assert_eq!(native.frame_limit(GENERATION), None);
        checked.release();
        pong(&mut client).await;

        send(&mut client, Message::Close(None)).await;
        step(socket, "socket finished")
            .await
            .expect("socket driver");
        drop(status_tx);
        step(watcher, "worker watcher finished")
            .await
            .expect("worker watcher");
    }

    #[tokio::test(start_paused = true)]
    async fn leg_free_shutdown_and_keepalive_use_existing_bounds() {
        let native = unbound();
        let (mut client, io) = pair().await;
        let socket = drive(&native, io, WsFamilyPorts::default());
        welcome(&mut client).await;
        advance(PING_INTERVAL - Duration::from_secs(1)).await;
        assert!(
            poll!(pin!(client.next())).is_pending(),
            "wire ping arrived early"
        );
        advance(Duration::from_secs(1)).await;
        // Read the wire ping without letting the WebSocket client queue a pong.
        let mut ping = [0; 2];
        step(client.get_mut().read_exact(&mut ping), "wire ping arrives")
            .await
            .expect("read empty ping frame");
        assert_eq!(ping, [0x89, 0x00]);
        advance(PING_TIMEOUT - Duration::from_secs(1)).await;
        assert!(
            poll!(pin!(client.next())).is_pending(),
            "keepalive closed early"
        );
        advance(Duration::from_secs(1)).await;
        close(&mut client, CloseCode::Error, "keepalive ping timeout").await;
        step(socket, "timed-out driver finished")
            .await
            .expect("socket driver");

        let (mut client, io) = pair().await;
        let socket = drive(&native, io, WsFamilyPorts::default());
        welcome(&mut client).await;
        send(
            &mut client,
            Message::Binary(vec![b'x'; MAX_MESSAGE + 1].into()),
        )
        .await;
        close(&mut client, CloseCode::Size, "Message too big").await;
        step(socket, "oversized frame closed socket")
            .await
            .expect("socket driver");

        let (mut client, io) = pair().await;
        let (events, mut event_rx) = mpsc::unbounded_channel();
        let socket = drive(&native, io, lifecycle(&events));
        welcome(&mut client).await;
        assert_eq!(
            step(event_rx.recv(), "connect callback").await,
            Some(Event::Connected("observer"))
        );
        step(native.shutdown(), "transport shuts down").await;
        close(&mut client, CloseCode::Away, SHUTDOWN).await;
        step(socket, "shutdown closed socket")
            .await
            .expect("socket driver");
        assert_eq!(
            event_rx.try_recv(),
            Ok(Event::Disconnected(
                "observer",
                WsDisconnectReason::DaemonShutdown
            ))
        );
        assert!(event_rx.try_recv().is_err());

        let (mut client, io) = pair().await;
        let late = drive(&native, io, lifecycle(&events));
        step(late, "new driver refused after shutdown")
            .await
            .expect("socket driver");
        assert!(matches!(
            step(client.next(), "refused transport closes").await,
            None | Some(Err(_))
        ));
        assert!(
            event_rx.try_recv().is_err(),
            "refused driver ran a lifecycle callback"
        );
    }

    #[tokio::test]
    async fn leg_free_welcome_precedes_hooks_and_python_publish_is_filtered() {
        let slot = TokenSlot::default();
        let _lease = slot.install(TOKEN.into());
        let native = transport(([127, 0, 0, 1], 1).into(), Some(slot));
        native
            .commit_bind(TOKEN, settings(), GENERATION.into())
            .expect("worker bound");
        let (events, mut event_rx) = mpsc::unbounded_channel();
        let (mut client, io) = pair().await;
        let socket = drive(&native, io, lifecycle(&events));
        welcome(&mut client).await;
        assert_eq!(
            step(event_rx.recv(), "connect callback").await,
            Some(Event::Connected("observer"))
        );

        send(
            &mut client,
            Message::text(r#"{"type":"subscribe","events":["terminal_output"]}"#),
        )
        .await;
        assert_eq!(
            read_json(&mut client).await,
            json!({"type": "subscribe_success", "events": ["terminal_output"]})
        );
        let ignored = json!({"type": "terminal_event", "terminal_id": "fixture"});
        let eligible = json!({"type": "terminal_output", "terminal_id": "fixture"});
        // This live socket is the transport's first connection. It has no private leg, so
        // the Python generation cannot widen its subscriptions.
        let mut ops = vec![Op::Subscribe {
            leg: ConnectionId::new(1),
            events: vec!["*".to_owned()],
        }];
        ops.extend([&ignored, &eligible].map(|filter| Op::Publish {
            filter: filter.clone(),
            batch: Batch::new(vec![filter.to_string()]).expect("bounded publish batch"),
        }));
        native
            .commit_publish(TOKEN, GENERATION, ops)
            .expect("active Python generation may publish");
        assert_eq!(read_json(&mut client).await, eligible);

        send(&mut client, Message::Close(None)).await;
        step(socket, "socket finished")
            .await
            .expect("socket driver");
        assert_eq!(
            event_rx.try_recv(),
            Ok(Event::Disconnected(
                "observer",
                WsDisconnectReason::SocketClose
            ))
        );
        assert!(event_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn leg_free_welcome_send_failure_disconnects_once() {
        let native = unbound();
        let (events, mut event_rx) = mpsc::unbounded_channel();
        let (client, io) = pair().await;
        drop(client);
        let socket = drive(&native, io, lifecycle(&events));
        step(socket, "failed welcome retired socket")
            .await
            .expect("socket driver");
        assert_eq!(
            event_rx.try_recv(),
            Ok(Event::Disconnected(
                "observer",
                WsDisconnectReason::SocketClose
            ))
        );
        assert!(event_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn leg_free_dispatch_accepts_binary_json() {
        let native = unbound();
        let (events, mut event_rx) = mpsc::unbounded_channel();
        let ports = WsFamilyPorts {
            claims: Some(Arc::new(ClaimPort {
                claim: &[WsClaim {
                    message_type: "owned_message",
                    schedule: |_| WsSchedule::OnLoop,
                }],
                events,
                gate: None,
            })),
            ..WsFamilyPorts::default()
        };
        let (mut client, io) = pair().await;
        let socket = drive(&native, io, ports);
        welcome(&mut client).await;
        send(
            &mut client,
            Message::Binary(br#"{"type":"owned_message"}"#.as_slice().into()),
        )
        .await;
        assert_eq!(
            step(event_rx.recv(), "binary claim reaches native handler").await,
            Some("owned_message")
        );
        send(&mut client, Message::Close(None)).await;
        step(socket, "socket finished")
            .await
            .expect("socket driver");
    }

    /// Durable work that reports its start, then its end once `release` fires.
    struct Held {
        events: mpsc::UnboundedSender<&'static str>,
        release: Notify,
    }

    impl WsClaimPort for Held {
        fn claims(&self) -> &'static [WsClaim] {
            &[WsClaim {
                message_type: "held",
                schedule: |_| durable("held"),
            }]
        }

        fn handle<'a>(
            &'a self,
            _: &'a WsConnection,
            _: &'static str,
            _: Value,
        ) -> BoxFut<'a, Result<(), WsHandlerError>> {
            Box::pin(async {
                self.events.send("started").expect("record start");
                self.release.notified().await;
                self.events.send("finished").expect("record finish");
                Ok(())
            })
        }
    }

    /// An open socket whose durable work runs until `work.release`.
    async fn holding(
        native: &NativeWs,
    ) -> (
        Client,
        JoinHandle<()>,
        Arc<Held>,
        mpsc::UnboundedReceiver<&'static str>,
    ) {
        let (events, mut seen) = mpsc::unbounded_channel();
        let work = Arc::new(Held {
            events,
            release: Notify::new(),
        });
        let ports = WsFamilyPorts {
            claims: Some(work.clone()),
            ..WsFamilyPorts::default()
        };
        let (mut client, io) = pair().await;
        let socket = drive(native, io, ports);
        welcome(&mut client).await;
        send(&mut client, Message::text(r#"{"type":"held"}"#)).await;
        assert_eq!(
            step(seen.recv(), "durable work starts").await,
            Some("started")
        );
        (client, socket, work, seen)
    }

    /// A supervisor whose stop was committed at `t0`.
    #[cfg(unix)]
    fn stopping_since(home: &std::path::Path, t0: Instant) -> BackendSupervisor {
        let claim = claim_pid_file(&home.join("gobby.pid"), PidRole::Daemon)
            .expect("PID file")
            .expect("free PID claim");
        let config = BackendConfig::from_command_json(home, None).expect("backend config");
        let supervisor =
            BackendSupervisor::with_runner(None, claim, config, RunnerMode::Rust).without_child();
        let request = StopRequest {
            intent: StopIntent::Stop,
            drain_terminals: true,
            source: "http_shutdown",
            marker: None,
        };
        let reservation = supervisor.stop_control().begin(t0);
        assert!(
            reservation.is_ok_and(|reservation| reservation.hand_off(request).is_ok()),
            "the stop commits"
        );
        supervisor
    }

    /// The usual stop: the durable drain gets its whole bound, though that is past T4's own
    /// allocation, and retention then gets that allocation from where the drain ended.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn a_stop_with_time_left_gives_durable_work_its_whole_bound() {
        let native = unbound();
        let (mut client, socket, work, mut seen) = holding(&native).await;
        let home = tempfile::tempdir().expect("home");
        let start = Instant::now();
        let supervisor = stopping_since(home.path(), start);
        let (task, _abort) = hanging_retention();
        let worked = DURABLE_STOP_TIMEOUT - Duration::from_millis(1);
        let (stopped, ()) = tokio::join!(
            end_services(
                Some(services(None, Some(task))),
                &supervisor,
                crate::comms_activation::lifetime::LeaseEnd::Ended,
                true,
                Some(&native),
                None,
            ),
            async {
                let early = timeout(worked, seen.recv()).await;
                assert!(
                    early.is_err(),
                    "the work ended before its release: {early:?}"
                );
                work.release.notify_one();
            }
        );
        stopped.expect("the services stop");
        assert_eq!(seen.try_recv(), Ok("finished"));
        assert_at_t4(start.elapsed() - worked);
        close(&mut client, CloseCode::Away, SHUTDOWN).await;
        step(socket, "socket finished")
            .await
            .expect("socket driver");
    }

    /// The communications owner ends before the sockets, which still carry its last events.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_communications_owner_ends_before_the_sockets() {
        use crate::state_services::tests::comms_end::{StuckOwner, with_comms};
        let native = unbound();
        let (mut client, socket, work, _seen) = holding(&native).await;
        work.release.notify_one();
        let home = tempfile::tempdir().expect("home");
        let (owner, comms) = StuckOwner::start().await.expect("the started owner");
        let supervisor = stopping_since(home.path(), Instant::now());
        let (stopped, ended_first) = tokio::join!(
            end_services(
                Some(with_comms(comms, services(None, None))),
                &supervisor,
                crate::comms_activation::lifetime::LeaseEnd::Ended,
                true,
                Some(&native),
                None,
            ),
            async {
                close(&mut client, CloseCode::Away, SHUTDOWN).await;
                owner.disconnects()
            }
        );
        stopped.expect("the services stop");
        assert!(ended_first, "a socket closed before the channels ended");
        step(socket, "socket finished")
            .await
            .expect("socket driver");
    }

    /// A shutdown cut while a socket is still closing leaves its durable work to the next call.
    #[tokio::test]
    async fn a_shutdown_cut_before_the_drain_is_finished_by_the_next_call() {
        let native = unbound();
        let (mut client, socket, work, mut seen) = holding(&native).await;
        {
            // One poll: the socket's own task has had no turn to close it.
            let cut = pin!(native.shutdown());
            assert!(poll!(cut).is_pending());
        }
        work.release.notify_one();
        step(native.shutdown(), "the next call finishes the shutdown").await;
        assert_eq!(seen.try_recv(), Ok("finished"));
        close(&mut client, CloseCode::Away, SHUTDOWN).await;
        step(socket, "socket finished")
            .await
            .expect("socket driver");
    }

    /// The worst stop: the worker left the sockets less than the durable bound. The drain is cut
    /// and its work aborted, the terminal host and retention still get T4's allocation, and the
    /// stop ends by its overall end.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_stop_out_of_time_cuts_the_sockets_and_keeps_the_hosts_allocation() {
        /// Time left for the sockets: enough to close them, too little for the drain's bound.
        const LEFT: Duration = Duration::from_millis(500);
        let native = unbound();
        let (mut client, socket, work, mut seen) = holding(&native).await;
        let home = gobby_test_support::signed_bash::launch_dir().expect("home");
        let binary = host_binary(home.path()).expect("host binary");
        let (mut host, _stdin, family) =
            running_host(home.path(), &binary, Duration::from_millis(100)).expect("host");
        let (task, _abort) = hanging_retention();
        let start = Instant::now();
        let supervisor = stopping_since(home.path(), start + LEFT - (TEARDOWN_END - T4_SERVICES));
        let stop = end_services(
            Some(services(Some(family), Some(task))),
            &supervisor,
            crate::comms_activation::lifetime::LeaseEnd::Ended,
            true,
            Some(&native),
            None,
        );
        timeout(LEFT + T4_SERVICES + Duration::from_secs(4), stop)
            .await
            .expect("the stop passed its overall end")
            .expect("the host drained inside its allocation");
        assert_at_t4(start.elapsed() - LEFT);
        step(host.wait(), "the drained host exits")
            .await
            .expect("host status");

        work.release.notify_one();
        step(native.shutdown(), "the next call has nothing to wait for").await;
        assert!(seen.try_recv().is_err(), "the cut drain aborted its work");
        close(&mut client, CloseCode::Away, SHUTDOWN).await;
        step(socket, "socket finished")
            .await
            .expect("socket driver");
    }
}
