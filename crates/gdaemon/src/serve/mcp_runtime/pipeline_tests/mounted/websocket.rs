use std::cell::Cell;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::body::Body;
use futures_util::{SinkExt, StreamExt};
use gobby_core::admission::AgentClaims;
use gobby_core::api_key_format;
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use hyper::{Request, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};
use tokio_tungstenite::{WebSocketStream, client_async};
use uuid::Uuid;

use super::{
    DEPLOYMENT, Fixture, create_approval_pipeline, run_to_approval, with_hook_database_on_prepared,
};
use crate::front_door::admission::agent::AuthorityUnavailable;
use crate::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use crate::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use crate::front_door::health::BackendState;
use crate::front_door::routes::RouteTable;
use crate::front_door::{FrontDoor, FrontDoorState};
use crate::websocket::broker::{Batch, ConnectionId, Registration};
use crate::websocket::transport::NativeWs;

type Socket = WebSocketStream<TcpStream>;
const IO_LIMIT: Duration = Duration::from_secs(5);

struct FixtureKey(String);

impl KeyResolver for FixtureKey {
    fn resolve<'a>(&'a self, hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async move {
            Ok((hash == self.0).then(|| KeyIdentity {
                user_id: "fixture-observer".into(),
                machine_id: "fixture-observer-machine".into(),
                key_id: "fixture-observer-key".into(),
            }))
        })
    }
}

struct FixtureCapability {
    session: String,
    project: String,
}

impl CapabilityLiveness for FixtureCapability {
    fn try_is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move {
            Ok(claims.session_id == self.session && claims.project_id == self.project)
        })
    }
}

#[test]
fn mounted_pipeline_respects_websocket_audience() -> Result<()> {
    let fixture = Fixture::new()?;
    with_hook_database_on_prepared(
        &mut tokio::runtime::Builder::new_current_thread(),
        |url| fixture.prepare(url),
        async |pool| {
            pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
            create_approval_pipeline(&pool, fixture.project).await?;
            let (context, stop) = fixture.start(&pool).await?;
            let context = Arc::new(context);
            let result = async {
                let mut listeners = JoinSet::new();
                let (mut state, cookie, bearer) = front_door(&fixture)?;
                state.context = Arc::clone(&context);
                let browser_addr = listen(state.clone(), &mut listeners).await?;
                let direct_addr = listen(
                    FrontDoorState {
                        ws_listener: true,
                        ..state
                    },
                    &mut listeners,
                )
                .await?;

                let mut confined = connect(browser_addr, Some(("cookie", &cookie))).await?;
                expect_welcome(&mut confined).await?;
                let registration = only_registration(&fixture)?;
                for selector in ["*", "pipeline_event", "pipeline_event:event=pipeline_started"] {
                    subscribe(&mut confined, selector).await?;
                    assert_eq!(
                        read_json(&mut confined).await?,
                        json!({"type": "error", "code": "ERROR", "message": "Browser message refused"})
                    );
                }
                let mut browser = connect(browser_addr, Some(("authorization", &bearer))).await?;
                let mut direct = connect(direct_addr, Some(("authorization", &bearer))).await?;
                for (socket, selector) in [(&mut browser, "pipeline_event"), (&mut direct, "*")] {
                    expect_welcome(socket).await?;
                    subscribe(socket, selector).await?;
                    assert_eq!(
                        read_json(socket).await?,
                        json!({"type": "subscribe_success", "events": [selector]})
                    );
                }
                let mut refused = connect(browser_addr, None).await?;
                let approval = run_to_approval(&fixture, &context).await?;

                let control = json!({"type": "pipeline_event", "event": "fixture_control"});
                let broker = &fixture.broker;
                assert!(broker.replace_server_subscriptions(
                    &registration,
                    &[],
                    vec!["pipeline_event:event=fixture_control".into()],
                ));
                let batch = Batch::new(vec![control.to_string()]).expect("small control frame");
                broker.publish(&control, &batch);
                for socket in [&mut browser, &mut direct] {
                    assert_run_frames(socket, &approval, &control).await?;
                }
                assert!(
                    read_json(&mut confined).await? == control,
                    "the first confined broadcast must be the inert control"
                );
                let Message::Close(Some(close)) = read(&mut refused).await? else {
                    anyhow::bail!("a refused connection must receive only its close frame");
                };
                assert_eq!(u16::from(close.code), 4401);
                assert_eq!(broker.connection_count(), 3);
                Ok(())
            }
            .await;
            stop.stop().await;
            result
        },
    )
}

fn front_door(fixture: &Fixture) -> Result<(FrontDoorState, String, String)> {
    let target = ([127, 0, 0, 1], 1).into();
    let secret = "fixture-front-door";
    let key = api_key_format::encode(&[31; 32]);
    let auth = AuthState::new(
        secret.into(),
        Some(Arc::new(FixtureKey(api_key_format::hash(&key)))),
        fixture.home.path().join("bootstrap.yaml"),
    )?;
    let registry = Arc::new(BrowserTestingRegistry::new());
    let claims = AgentClaims {
        kind: "session".into(),
        session_id: Uuid::new_v4().to_string(),
        project_id: Uuid::new_v4().to_string(),
        machine_id: fixture.machine.to_string(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: 0,
    };
    assert_ne!(claims.project_id, fixture.project.to_string());
    let token = registry.mint("fixture-observer", &claims);
    let mut state = FrontDoorState::new(target, BackendState::Down, Arc::new(auth))
        .with_browser_testing(
            BrowserTestingOwner::Native,
            registry,
            Arc::new(FixtureCapability {
                session: claims.session_id,
                project: claims.project_id,
            }),
        );
    let settings = serde_json::from_value(json!({
        "max_message_size": 65536,
        "ping_interval": 30,
        "ping_timeout": 10,
    }))?;
    state.native_ws = NativeWs::new(fixture.broker.clone(), secret.into(), None, target)
        .with_leg_free(Some(settings));
    state.credential_home = Some(Arc::from(fixture.home.path()));
    Ok((
        state,
        format!("gobby_session={token}"),
        format!("Bearer {key}"),
    ))
}

async fn listen(state: FrontDoorState, listeners: &mut JoinSet<()>) -> Result<SocketAddr> {
    let table = RouteTable::new(&[], &BTreeMap::new(), &state);
    let door = Arc::new(FrontDoor::new(state, table));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    listeners.spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((stream, peer)) = accepted else { break };
                    let door = Arc::clone(&door);
                    connections.spawn(async move {
                        let service = service_fn(move |request: Request<hyper::body::Incoming>| {
                            let door = Arc::clone(&door);
                            async move {
                                Ok::<_, Infallible>(door.handle(request.map(Body::new), peer, false).await)
                            }
                        });
                        let _ = http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), service)
                            .with_upgrades()
                            .await;
                    });
                }
                Some(_) = connections.join_next(), if !connections.is_empty() => {}
            }
        }
    });
    Ok(address)
}

async fn connect(addr: SocketAddr, header: Option<(&'static str, &str)>) -> Result<Socket> {
    let mut request = format!("ws://{addr}/ws").into_client_request()?;
    if let Some((name, value)) = header {
        request.headers_mut().insert(name, value.parse()?);
    }
    timeout(IO_LIMIT, async {
        let (socket, _) = client_async(request, TcpStream::connect(addr).await?).await?;
        Ok(socket)
    })
    .await?
}

async fn read(socket: &mut Socket) -> Result<Message> {
    Ok(timeout(IO_LIMIT, socket.next())
        .await?
        .context("expected a frame from the loopback front door")??)
}

async fn read_json(socket: &mut Socket) -> Result<Value> {
    let Message::Text(frame) = read(socket).await? else {
        anyhow::bail!("expected a text frame from the loopback front door");
    };
    Ok(serde_json::from_str(frame.as_str())?)
}

async fn expect_welcome(socket: &mut Socket) -> Result<()> {
    assert_eq!(read_json(socket).await?["type"], "connection_established");
    Ok(())
}

async fn subscribe(socket: &mut Socket, selector: &str) -> Result<()> {
    let request = json!({"type": "subscribe", "events": [selector]});
    timeout(IO_LIMIT, socket.send(Message::text(request.to_string()))).await??;
    Ok(())
}

fn only_registration(fixture: &Fixture) -> Result<Registration> {
    // Only the first admitted socket exists here. Discover its real broker ID via
    // the server's selection API without sending a frame or assuming ID allocation.
    let admitted = Cell::new(None);
    let probe = Batch::text("fixture probe".into()).expect("small probe frame");
    fixture.broker.publish_where(&probe, &|connection| {
        let id = ConnectionId::new(connection.get());
        assert!(admitted.replace(Some(id)).is_none());
        false
    });
    admitted
        .get()
        .and_then(|id| fixture.broker.observation_registration(id))
        .context("the admitted socket must have a live broker registration")
}

async fn assert_run_frames(
    socket: &mut Socket,
    approval: &gobby_pipelines::executor::ApprovalRequired,
    control: &Value,
) -> Result<()> {
    let mut frame = read_json(socket).await?;
    assert_eq!(frame["event"], "pipeline_started");
    loop {
        assert_eq!(frame["type"], "pipeline_event");
        assert_eq!(frame["execution_id"], json!(approval.execution_id));
        let next = read_json(socket).await?;
        if &next == control {
            break;
        }
        frame = next;
    }
    assert_eq!(frame["event"], "approval_required");
    assert!(
        frame["token"].as_str() == Some(approval.token.as_str()),
        "the approval event must retain the fixture token"
    );
    Ok(())
}
