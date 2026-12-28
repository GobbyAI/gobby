//! Who hears communications events, on sockets that Python's worker serves too.

use std::sync::Arc;

use gobby_core::admission::{AgentClaims, Caller, Confinement};
use gobby_core::family::FramePublisher;
use gobby_daemon::websocket::broker::BroadcastBrokerPublisher;
use gobby_daemon::websocket::registry::WsRegistry;
use serde_json::json;
use tokio_tungstenite::tungstenite::Message;

use super::{BROWSER, Harness, Public, caller, serve_public_as, subscribe_op, wait_connections};

fn agent() -> Caller {
    Caller::Agent(AgentClaims {
        kind: "session".into(),
        session_id: "transport-session".into(),
        project_id: "transport-project".into(),
        machine_id: "transport-machine".into(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    })
}

fn confined() -> Caller {
    Caller::BrowserConfined(Confinement {
        user_id: "transport-user".into(),
        project_id: "transport-project".into(),
        session_id: None,
        run_id: None,
        expires_at: i64::MAX,
    })
}

/// Python selects by subscription only, so every caller it lets in hears the whole event.
#[tokio::test]
async fn a_worker_socket_of_every_caller_hears_message_events() {
    let login = Caller::Browser {
        user_id: "transport-user".into(),
    };
    let event = json!({
        "type": "communications_event",
        "event": "comms.message_received",
        "message": {"content": "synthetic text"},
    });
    for (name, caller) in [
        ("api key", Some(caller())),
        ("login", Some(login)),
        ("agent", Some(agent())),
        ("confined browser", Some(confined())),
        ("no caller", None),
    ] {
        let python_confined = matches!(caller, Some(Caller::BrowserConfined(_)));
        let mut h = Harness::start().await;
        let generation = h.bind().await;
        let registry = Arc::new(WsRegistry::default());
        h.public = serve_public_as(h.native.clone(), caller, Some(registry)).await;
        let ready = json!({
            "type": "bridge_ready", "version": 1, "generation": generation,
            "admitted": true, "confined": python_confined,
        });
        let first = Some(Message::text(ready.to_string()));
        let (stream, head, rest, mut leg) = h.open(BROWSER, &[], first).await;
        let mut public = Public::upgraded(stream, head, rest).await;
        leg.welcome(&mut public).await;
        wait_connections(&h.broker, 1).await;
        if python_confined {
            // A confined socket hears only what the server subscribes it to.
            let events = ["communications_event:type=communications_event"];
            h.publish(json!([subscribe_op(leg.id(), &events)])).await;
        }
        BroadcastBrokerPublisher::new(h.broker.clone())
            .publish_frames(&event, vec![event.to_string()])
            .expect("bounded frame");
        assert_eq!(public.text(name).await, event.to_string(), "{name}");
    }
}
