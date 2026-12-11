use std::sync::{Arc, Mutex};

use axum::Router;
use gobby_core::admission::{AgentClaims, Caller};
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::websocket::{
    WsClaim, WsClaimPort, WsConnection, WsDisconnectReason, WsFamilyPorts, WsFrame, WsHandlerError,
    WsLifecyclePort, WsSchedule,
};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::admission::browser::CapabilityLiveness;
use gobby_daemon::front_door::auth::{KeyIdentity, KeyResolver, ResolveFuture};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

pub(crate) const MESSAGE_TYPE: &str = "synthetic_family_message";

pub(crate) const BRIDGED_WELCOME: &str = r#"{"type":"welcome"}"#;
pub(crate) const CONNECTED_REPLY: &str = r#"{"type":"fixture_connected"}"#;
pub(crate) const FIXTURE_USER: &str = "seam-fixture-user";
pub(crate) const FIXTURE_PROJECT: &str = "seam-fixture-project";
pub(crate) const FIXTURE_SESSION: &str = "seam-fixture-session";
pub(crate) const FIXTURE_MACHINE: &str = "seam-fixture-machine";
pub(crate) const FIXTURE_KEY: &str = "seam-fixture-key";
pub(crate) const TERMINAL_ATTACH: &str = "terminal_attach";

pub(crate) fn confined_refusal_frame() -> String {
    let recording: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/seam_ws/frame_confined_type.json"
    ))
    .expect("valid Python recording");
    recording["response"][0]
        .as_str()
        .expect("recorded refusal frame")
        .to_owned()
}

pub(crate) fn fixture_key() -> String {
    api_key_format::encode(&[31; 32])
}

pub(crate) fn fixture_caller() -> Caller {
    Caller::ApiKey {
        user_id: FIXTURE_USER.into(),
        machine_id: FIXTURE_MACHINE.into(),
        key_id: FIXTURE_KEY.into(),
    }
}

pub(crate) struct FixtureKeys(pub(crate) String);

impl KeyResolver for FixtureKeys {
    fn resolve<'a>(&'a self, hash: &'a str) -> ResolveFuture<'a> {
        let identity = (self.0 == hash).then(|| KeyIdentity {
            user_id: FIXTURE_USER.into(),
            machine_id: FIXTURE_MACHINE.into(),
            key_id: FIXTURE_KEY.into(),
        });
        Box::pin(async move { Ok(identity) })
    }
}

pub(crate) struct LiveFixture;

impl CapabilityLiveness for LiveFixture {
    fn is_live<'a>(&'a self, claims: &'a AgentClaims) -> BoxFut<'a, bool> {
        Box::pin(async { claims.session_id == FIXTURE_SESSION })
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum BridgeEvent {
    Connected(Caller),
    Handled(Caller, &'static str, Value),
    Disconnected(WsDisconnectReason),
}

pub(crate) struct BridgeProbe {
    pub(crate) events: mpsc::UnboundedSender<BridgeEvent>,
    pub(crate) gate: tokio::sync::Mutex<Option<oneshot::Receiver<()>>>,
    pub(crate) announce_lifecycle: bool,
}

impl WsClaimPort for BridgeProbe {
    fn claims(&self) -> &'static [WsClaim] {
        &[
            WsClaim {
                message_type: MESSAGE_TYPE,
                schedule: |_| WsSchedule::OnLoop,
            },
            WsClaim {
                message_type: TERMINAL_ATTACH,
                schedule: |frame| WsSchedule::OffLoop {
                    chain_key: frame["terminal_id"].as_str().unwrap_or_default().into(),
                },
            },
        ]
    }

    fn handle<'a>(
        &'a self,
        connection: &'a WsConnection,
        kind: &'static str,
        frame: Value,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            let reply = json!({"type": "fixture_handled", "tag": frame["tag"]}).to_string();
            let held = frame["hold"] == true;
            let _ = self
                .events
                .send(BridgeEvent::Handled(connection.caller.clone(), kind, frame));
            if held {
                let gate = self.gate.lock().await.take().expect("a held fixture claim");
                gate.await.expect("release held fixture claim");
            }
            connection
                .sender
                .send(WsFrame::Text(reply))
                .await
                .map_err(|_| WsHandlerError)
        })
    }
}

impl WsLifecyclePort for BridgeProbe {
    fn connected<'a>(
        &'a self,
        connection: &'a WsConnection,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            if self.announce_lifecycle {
                let _ = self
                    .events
                    .send(BridgeEvent::Connected(connection.caller.clone()));
                connection
                    .sender
                    .send(WsFrame::Text(CONNECTED_REPLY.into()))
                    .await
                    .map_err(|_| WsHandlerError)?;
            }
            Ok(())
        })
    }

    fn disconnected<'a>(
        &'a self,
        _: &'a WsConnection,
        reason: WsDisconnectReason,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            if self.announce_lifecycle {
                let _ = self.events.send(BridgeEvent::Disconnected(reason));
            }
            Ok(())
        })
    }
}

pub(crate) struct BridgeFamily(pub(crate) Mutex<Option<Arc<BridgeProbe>>>);

impl RouteFamily<FrontDoorState> for BridgeFamily {
    fn name(&self) -> &'static str {
        "seam_bridge_fixture"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn websocket(&self, _: &FrontDoorState) -> WsFamilyPorts {
        let port = self
            .0
            .lock()
            .unwrap()
            .take()
            .expect("one fixture route table");
        WsFamilyPorts {
            claims: Some(port.clone()),
            lifecycle: Some(port),
            conversation_ids: None,
        }
    }
}
