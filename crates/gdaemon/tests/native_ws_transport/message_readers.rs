//! Who hears that messages changed, on sockets that Python's worker serves too.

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

/// Only a verified caller who may list messages hears it. Python's view of the socket can
/// take that away and never grants it.
#[tokio::test]
async fn a_worker_socket_tells_only_message_readers_that_messages_changed() {
    let login = Caller::Browser {
        user_id: "transport-user".into(),
    };
    let changed = json!({"type": "communications_event"});
    let marker = json!({"type": "config_event"});
    let mut heard = Vec::new();
    for (name, caller, python_confined) in [
        ("api key", Some(caller()), false),
        ("login", Some(login), false),
        ("agent", Some(agent()), false),
        ("confined browser", Some(confined()), true),
        ("api key that Python confines", Some(caller()), true),
        ("no caller", None, false),
    ] {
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
            let events = [
                "communications_event:type=communications_event",
                "config_event:type=config_event",
            ];
            h.publish(json!([subscribe_op(leg.id(), &events)])).await;
        }
        let publisher = BroadcastBrokerPublisher::new(h.broker.clone());
        for event in [&changed, &marker] {
            publisher
                .publish_frames(event, vec![event.to_string()])
                .expect("bounded frame");
        }
        let first = public.text(name).await;
        let reads = first == changed.to_string();
        if reads {
            assert_eq!(public.text(name).await, marker.to_string(), "{name}");
        } else {
            assert_eq!(first, marker.to_string(), "{name}");
        }
        heard.push((name, reads));
    }
    assert_eq!(
        heard,
        [
            ("api key", true),
            ("login", true),
            ("agent", false),
            ("confined browser", false),
            ("api key that Python confines", false),
            ("no caller", false),
        ]
    );
}
