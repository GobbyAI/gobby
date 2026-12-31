use std::time::Duration;

use gobby_agents::node_cancel::NodeSignal;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use serde_json::{Value, json};
use tokio::time::Instant;
use uuid::Uuid;

use super::*;
use crate::node_commands::CONTRACT_VERSION;
use crate::nodes::registry::CommandReceiver;

const NODE: Uuid = Uuid::from_u128(1);

fn connected() -> (ConnectedNodes, CommandReceiver) {
    let db = Pool::build(
        "postgresql://unused@127.0.0.1/unused",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-test-run-cancel".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )
    .expect("build without connecting");
    let nodes = Arc::new(HubNodes {
        db: Arc::new(db),
        registry: Default::default(),
        timing: Default::default(),
    });
    let (connection, _close, commands) = nodes.registry.register(NODE);
    assert!(nodes.registry.mark_live(NODE, connection));
    (ConnectedNodes(Some(nodes)), commands)
}

fn stop(signal: NodeSignal, close_terminal: bool) -> NodeStop {
    NodeStop {
        machine_id: NODE,
        run_id: Uuid::from_u128(2),
        terminal_id: Uuid::from_u128(3),
        signal,
        close_terminal,
    }
}

async fn sent(commands: &mut CommandReceiver) -> Value {
    let frame = tokio::time::timeout(Duration::from_secs(1), commands.recv())
        .await
        .expect("cancel frame deadline")
        .expect("cancel frame");
    serde_json::to_value(frame).unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_stop_is_sent_as_one_cancel_command_and_its_reply_is_read() {
    let (nodes, mut commands) = connected();
    for (signal, wire_signal, close_terminal, reply, expected) in [
        (
            NodeSignal::Term,
            "TERM",
            true,
            json!({"ok": true, "result": {"stopped": true}}),
            NodeAnswer::Stopped,
        ),
        (
            NodeSignal::Kill,
            "KILL",
            false,
            json!({"ok": true, "result": {"stopped": false}}),
            NodeAnswer::StillRunning,
        ),
        (
            NodeSignal::Term,
            "TERM",
            true,
            json!({"ok": true, "result": {"accepted": true}}),
            NodeAnswer::Unreadable,
        ),
        (
            NodeSignal::Term,
            "TERM",
            true,
            json!({"ok": false, "error": {"code": "not_found", "message": "no such run", "stage": "none"}}),
            NodeAnswer::Failed("not_found".into()),
        ),
    ] {
        let (answer, ()) = tokio::join!(nodes.cancel(stop(signal, close_terminal)), async {
            let frame = sent(&mut commands).await;
            let request_id = frame["request_id"].as_str().expect("request id");
            assert!(Uuid::parse_str(request_id).is_ok());
            assert_eq!(
                frame,
                json!({"type": "command", "v": CONTRACT_VERSION, "request_id": request_id, "command": "agent.cancel", "payload": {"run_id": Uuid::from_u128(2), "terminal_id": Uuid::from_u128(3), "signal": wire_signal, "close_terminal": close_terminal}})
            );
            let mut reply = reply;
            reply["type"] = json!("reply");
            reply["v"] = json!(CONTRACT_VERSION);
            reply["request_id"] = json!(request_id);
            commands.resolve(serde_json::from_value(reply).expect("valid node reply"));
        });
        assert_eq!(answer, expected);
    }
    assert!(
        tokio::time::timeout(Duration::from_secs(1), commands.recv())
            .await
            .is_err(),
        "a stop was sent more than once"
    );
}

#[tokio::test(start_paused = true)]
async fn a_node_that_is_not_connected_fails_the_stop_as_offline() {
    let offline = NodeAnswer::Failed("node_offline".into());
    let term = stop(NodeSignal::Term, true);
    assert_eq!(ConnectedNodes(None).cancel(term).await, offline);

    let (nodes, _commands) = connected();
    let elsewhere = NodeStop {
        machine_id: Uuid::from_u128(9),
        ..term
    };
    assert_eq!(nodes.cancel(elsewhere).await, offline);
}

#[tokio::test(start_paused = true)]
async fn a_node_that_never_replies_or_disconnects_fails_the_stop() {
    let (nodes, mut commands) = connected();
    let started = Instant::now();
    let (answer, _) = tokio::join!(
        nodes.cancel(stop(NodeSignal::Term, true)),
        sent(&mut commands)
    );
    assert_eq!(answer, NodeAnswer::Failed("node_timeout".into()));
    assert_eq!(started.elapsed(), Duration::from_secs(30));

    let (answer, ()) = tokio::join!(nodes.cancel(stop(NodeSignal::Term, true)), async move {
        sent(&mut commands).await;
        drop(commands);
    });
    assert_eq!(answer, NodeAnswer::Failed("channel_closed".into()));
}
