//! The order in which a served stop ends the families, the public sockets and the owner.

use futures_util::{SinkExt as _, StreamExt as _};
use gobby_core::api_key_format;
use gobby_core::family::lifecycle::{Activation, HookError, StopFailure, StopMode};
use gobby_core::family::websocket::{
    WsClaim, WsClaimPort, WsConnection, WsDisconnectReason, WsFamilyPorts, WsHandlerError,
    WsLifecyclePort, WsSchedule,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

use super::*;
use crate::front_door::auth::{KeyIdentity, ResolveFuture};
use crate::lifecycle::backend::{BackendConfig, BackendStatus, BackendSupervisor};
use crate::lifecycle::pid_file::{Role, claim_pid_file};
use crate::lifecycle::stop::budget::{T4_SERVICES, TEARDOWN_END};
use crate::lifecycle::stop::control::{StopIntent, StopRequest};
use crate::state::RuntimeState;
use crate::websocket::broker::BroadcastBroker;

/// How long the family's deactivation takes, so that work which does not wait for it runs first.
const DEACTIVATION: Duration = Duration::from_millis(200);

/// What the fixture family saw, each shutdown step with whether the runtime owner still ran.
#[derive(Debug, PartialEq)]
enum Step {
    Activated,
    DurableStarted,
    Deactivated { owner: bool },
    Disconnected(WsDisconnectReason, bool),
    DurableFinished { owner: bool },
}

struct Probe {
    steps: mpsc::UnboundedSender<Step>,
    /// Its sender is the supervisor's, which the owner drops when it ends.
    owner: watch::Receiver<BackendStatus>,
    /// Lets the durable claim finish, once the disconnect hook ran.
    disconnected: Notify,
    /// The disconnect hook never returns.
    hangs: bool,
}

impl Probe {
    fn saw(&self, step: Step) {
        let _ = self.steps.send(step);
    }

    fn owner_runs(&self) -> bool {
        self.owner.has_changed().is_ok()
    }
}

impl WsClaimPort for Probe {
    fn claims(&self) -> &'static [WsClaim] {
        &[WsClaim {
            message_type: "fixture_durable",
            schedule: |_| WsSchedule::Durable {
                chain_key: "fixture".into(),
            },
        }]
    }

    fn handle<'a>(
        &'a self,
        _connection: &'a WsConnection,
        _message_type: &'static str,
        _frame: Value,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async {
            self.saw(Step::DurableStarted);
            self.disconnected.notified().await;
            self.saw(Step::DurableFinished {
                owner: self.owner_runs(),
            });
            Ok(())
        })
    }
}

impl WsLifecyclePort for Probe {
    fn disconnected<'a>(
        &'a self,
        _connection: &'a WsConnection,
        reason: WsDisconnectReason,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            self.saw(Step::Disconnected(reason, self.owner_runs()));
            if self.hangs {
                std::future::pending::<()>().await;
            }
            self.disconnected.notify_one();
            Ok(())
        })
    }
}

struct ProbeFamily(Arc<Probe>);

impl RouteFamily<FrontDoorState> for ProbeFamily {
    fn name(&self) -> &'static str {
        "fixture_shutdown_order"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> axum::Router<FrontDoorState> {
        axum::Router::new()
    }

    fn websocket(&self, _state: &FrontDoorState) -> WsFamilyPorts {
        WsFamilyPorts {
            claims: Some(self.0.clone()),
            lifecycle: Some(self.0.clone()),
            conversation_ids: None,
        }
    }

    fn activate<'a>(
        &'a self,
        _activation: &'a mut Activation<'_>,
    ) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async {
            self.0.saw(Step::Activated);
            Ok(())
        })
    }

    fn deactivate<'a>(&'a self, _mode: StopMode) -> BoxFut<'a, Result<(), StopFailure>> {
        Box::pin(async {
            tokio::time::sleep(DEACTIVATION).await;
            self.0.saw(Step::Deactivated {
                owner: self.0.owner_runs(),
            });
            Ok(())
        })
    }
}

/// Resolves the fixture's one API key.
struct OneKey(String);

impl KeyResolver for OneKey {
    fn resolve<'a>(&'a self, hash: &'a str) -> ResolveFuture<'a> {
        let identity = (self.0 == hash).then(|| KeyIdentity {
            user_id: "fixture-user".into(),
            machine_id: "fixture-machine".into(),
            key_id: "fixture-key".into(),
        });
        Box::pin(async move { Ok(identity) })
    }
}

/// How the stop reaches the daemon.
#[derive(Clone, Copy, Debug)]
enum Stop {
    /// A signal under this runner.
    Signal(RunnerMode),
    /// A stop an HTTP route committed.
    Http,
    /// An HTTP stop committed [`CUT_AFTER`] before its socket cut, while the disconnect hook
    /// never returns.
    HttpExpiring,
}

/// How long after an [`Stop::HttpExpiring`] commit its socket shutdown is cut: after the
/// family's deactivation, so the hook has started.
const CUT_AFTER: Duration = Duration::from_secs(1);

/// Serves one leg-free socket with durable work in flight, stops the daemon as `stop` says,
/// and returns the family's shutdown steps and the socket's last frame.
async fn stopped_by(stop: Stop) -> Result<(Vec<Step>, Message)> {
    let home = tempfile::tempdir()?;
    let runner = match stop {
        Stop::Signal(runner) => runner,
        Stop::Http | Stop::HttpExpiring => RunnerMode::Rust,
    };
    let claim =
        claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?.context("test PID claim")?;
    let config = BackendConfig::from_command_json(home.path(), None)?;
    let write_token = config.write_token.clone();
    let supervisor = BackendSupervisor::with_runner(None, claim, config, runner).without_child();
    let control = supervisor.stop_control();
    let mut status = supervisor.subscribe();
    let (steps, mut seen) = mpsc::unbounded_channel();
    let family: &'static ProbeFamily = Box::leak(Box::new(ProbeFamily(Arc::new(Probe {
        steps,
        owner: supervisor.subscribe(),
        disconnected: Notify::new(),
        hangs: matches!(stop, Stop::HttpExpiring),
    }))));
    let families: &'static [&'static dyn RouteFamily<FrontDoorState>] =
        Box::leak(Box::new([family as &dyn RouteFamily<FrontDoorState>]));
    let routes = BTreeMap::from([(family.name().to_owned(), RouteBackend::Native)]);
    let started = crate::family_start::prepare(crate::family_start::PrepareInputs {
        serve_pool: None,
        home: home.path().to_owned(),
        routes: routes.clone(),
        publisher: Arc::new(NoFrames),
        backend: None,
        lease: None,
        epoch_source: Arc::new(UnreadableUntilSet::storing(json!({}), true)),
        cpu_count: 8,
        families: families.to_vec(),
        extensions: Extensions::new(),
        startup: None,
    })
    .await
    .map_err(|failure| anyhow::anyhow!("{}: {}", failure.family, failure.message))?;
    let bootstrap = HubDatabaseBootstrap {
        mode: RunMode::Standalone,
        hub_daemon_url: None,
        hub_cert: None,
        database_url: None,
        api_key: None,
        daemon_url: None,
        bind_host: DEFAULT_BIND_HOST.to_owned(),
        daemon_port: 0,
        websocket_port: 0,
        ui_port: 0,
        front_door: FrontDoorBootstrap {
            routes: routes.clone(),
            ..FrontDoorBootstrap::default()
        },
    };
    let owner = Owner {
        state: Arc::new(RuntimeState {
            mode: RunMode::Standalone,
            lease: None,
            lease_state: None,
            backend: supervisor.subscribe(),
            backend_wait: supervisor.subscribe_wait(),
            write_token,
            terminal_route: Default::default(),
        }),
        supervisor,
        terminals: terminal_route_latch(&routes)?,
        bootstrap,
        home: home.path().to_owned(),
        started: Ok(started),
        delivery: None,
    };

    let key = api_key_format::encode(&[31; 32]);
    let resolver = OneKey(api_key_format::hash(&key));
    let auth = AuthState::new(
        "fixture-secret".into(),
        Some(Arc::new(resolver)),
        Default::default(),
    )?;
    let backend: SocketAddr = ([127, 0, 0, 1], 1).into();
    let settings = serde_json::from_value(json!({
        "max_message_size": 65536,
        "ping_interval": 30,
        "ping_timeout": 10,
    }))?;
    let native_ws = NativeWs::new(
        BroadcastBroker::default(),
        "fixture-secret".into(),
        None,
        backend,
    )
    .with_leg_free(Some(settings));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let doors = Doors {
        listeners: vec![PublicListener {
            listener,
            backend,
            ws_listener: false,
        }],
        routes: &routes,
        tls: None,
        auth: Arc::new(auth),
        shared: ListenerShared {
            families,
            native_ws: Some(native_ws),
            start_form: Some(StartForm::NoWorker),
            ..ListenerShared::default()
        },
    };

    let (signalled, arrived) = tokio::sync::oneshot::channel::<()>();
    let arrived = async {
        if arrived.await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    let committed = (runner == RunnerMode::Rust).then(|| control.clone());
    let served = serve_owned(owner, doors, Vec::new(), signal_stop(arrived, committed));
    let mut teardown = None;
    let client = async {
        anyhow::ensure!(seen.recv().await == Some(Step::Activated));
        status
            .wait_for(|status| matches!(status, BackendStatus::Stopped))
            .await
            .context("the childless lifetime began")?;
        let mut request = format!("ws://{addr}/ws").into_client_request()?;
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {key}").parse()?);
        let (mut socket, _) =
            tokio_tungstenite::client_async(request, TcpStream::connect(addr).await?).await?;
        let welcome = socket.next().await.context("the welcome frame")??;
        anyhow::ensure!(
            welcome.to_text()?.contains("connection_established"),
            "{welcome}"
        );
        socket
            .send(Message::text(r#"{"type":"fixture_durable"}"#))
            .await?;
        anyhow::ensure!(seen.recv().await == Some(Step::DurableStarted));
        match stop {
            Stop::Signal(_) => {
                let _ = signalled.send(());
            }
            Stop::Http | Stop::HttpExpiring => {
                let request = StopRequest {
                    intent: StopIntent::Stop,
                    drain_terminals: false,
                    source: "http_shutdown",
                    marker: None,
                };
                let mut t0 = tokio::time::Instant::now();
                if matches!(stop, Stop::HttpExpiring) {
                    t0 -= TEARDOWN_END - T4_SERVICES - CUT_AFTER;
                    teardown = Some(t0 + TEARDOWN_END);
                }
                let reservation = control.begin(t0);
                anyhow::ensure!(
                    reservation.is_ok_and(|reservation| reservation.hand_off(request).is_ok()),
                    "the running supervisor receives the committed stop"
                );
            }
        }
        anyhow::Ok(socket.next().await.context("the close frame")??)
    };
    let (by_signal, last) = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::try_join!(served, client)
    })
    .await
    .context("the stop did not end")??;
    if let Some(teardown) = teardown {
        let late = tokio::time::Instant::now().saturating_duration_since(teardown);
        anyhow::ensure!(
            late.is_zero(),
            "serve ended {late:?} after the stop's teardown end"
        );
    }
    anyhow::ensure!(by_signal == matches!(stop, Stop::Signal(_)), "{stop:?}");
    let mut shutdown = Vec::new();
    while let Ok(step) = seen.try_recv() {
        shutdown.push(step);
    }
    Ok((shutdown, last))
}

/// What [`stopped_by`] returns however the stop arrives. The families deactivate first. The
/// sockets then close with 1001 and run their disconnect hooks, and their durable work drains.
/// All of it ends before the runtime owner does.
fn in_order() -> (Vec<Step>, Message) {
    let steps = vec![
        Step::Deactivated { owner: true },
        Step::Disconnected(WsDisconnectReason::DaemonShutdown, true),
        Step::DurableFinished { owner: true },
    ];
    let close = CloseFrame {
        code: CloseCode::Away,
        reason: "Server shutting down".into(),
    };
    (steps, Message::Close(Some(close)))
}

#[tokio::test]
async fn a_signal_stop_deactivates_families_before_sockets_disconnect() -> Result<()> {
    let stopped = stopped_by(Stop::Signal(RunnerMode::Python)).await?;
    assert_eq!(stopped, in_order());
    Ok(())
}

#[tokio::test]
async fn a_rust_runner_signal_stop_deactivates_families_before_sockets_disconnect() -> Result<()> {
    let stopped = stopped_by(Stop::Signal(RunnerMode::Rust)).await?;
    assert_eq!(stopped, in_order());
    Ok(())
}

#[tokio::test]
async fn an_http_stop_drains_sockets_before_the_owner_ends() -> Result<()> {
    let stopped = stopped_by(Stop::Http).await?;
    assert_eq!(stopped, in_order());
    Ok(())
}

/// The owner cuts a socket shutdown that waits on a hook, and serve then leaves that hook to
/// the process end: it neither waits on it again nor outlasts the stop's teardown end.
#[tokio::test]
async fn a_cut_socket_shutdown_keeps_the_stop_inside_its_teardown_end() -> Result<()> {
    let (steps, last) = stopped_by(Stop::HttpExpiring).await?;
    assert!(
        matches!(
            steps.as_slice(),
            [
                Step::Deactivated { owner: true },
                Step::Disconnected(WsDisconnectReason::DaemonShutdown, _),
            ]
        ),
        "{steps:?}"
    );
    assert_eq!(last, in_order().1);
    Ok(())
}
