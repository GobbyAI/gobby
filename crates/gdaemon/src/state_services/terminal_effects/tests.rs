use std::time::Duration;

use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_terminals::write::LeaseClaim;
use tokio::sync::watch;

use super::*;
use crate::lifecycle::worker_exchange::QUEUE_DEPTH;
use crate::lifecycle::worker_ops::tests::{Answer, FakeWorker, rig};

#[path = "lost_lease_tests.rs"]
mod lost_lease;

#[cfg(unix)]
#[path = "native_stop_tests.rs"]
mod native_stop;

const OP: &str = "terminal_operator_write";

fn fixture() -> (Value, Terminal, OperatorWrite) {
    // The worker decodes this same request in its Python contract test.
    let wire: Value = serde_json::from_str(include_str!(
        "../../../../../tests/worker/fixtures/terminal_operator_write.json"
    ))
    .unwrap();
    let terminal = serde_json::from_value(wire["terminal"].clone()).unwrap();
    let request = OperatorWrite {
        lease: LeaseClaim {
            attachment_id: Uuid::from_u128(2),
            generation: 1,
        },
        kind: Kind::Input,
        action_key: "ws:00000000000000000000000000000002:1".into(),
        payload: "\u{3}".into(),
    };
    (wire, terminal, request)
}

fn unavailable() -> OperatorWriteOutcome {
    OperatorWriteOutcome::Refused {
        reason: "runtime_unavailable".into(),
    }
}

fn unknown() -> OperatorWriteOutcome {
    OperatorWriteOutcome::Indeterminate {
        reason: "indeterminate_backend".into(),
    }
}

#[tokio::test(start_paused = true)]
async fn terminal_operator_adapter_sends_the_worker_contract_and_reads_outcomes() {
    let (wire, terminal, mut request) = fixture();
    let rig = rig([
        Answer::Reply(json!({"outcome": "delivered", "reason": null})),
        Answer::Reply(json!({"outcome": "refused", "reason": "held"})),
        Answer::Reply(json!({"outcome": "indeterminate", "reason": "partial"})),
        Answer::Reply(json!({"outcome": "delivered"})),
    ]);
    let ops = WorkerOps::new(watch::channel(Some(rig.ops.clone())).1);

    assert_eq!(
        operator(Some(&ops), &terminal, &request).await,
        OperatorWriteOutcome::Delivered
    );
    request.kind = Kind::Paste;
    request.payload = "pasted".into();
    assert_eq!(
        operator(Some(&ops), &terminal, &request).await,
        OperatorWriteOutcome::Refused {
            reason: "held".into()
        }
    );
    assert_eq!(
        operator(Some(&ops), &terminal, &request).await,
        OperatorWriteOutcome::Indeterminate {
            reason: "partial".into()
        }
    );
    assert_eq!(operator(Some(&ops), &terminal, &request).await, unknown());

    let mut paste = wire.clone();
    paste["kind"] = json!("paste");
    paste["payload"] = json!("pasted");
    assert_eq!(
        rig.worker.frames(),
        vec![
            (OP.into(), wire),
            (OP.into(), paste.clone()),
            (OP.into(), paste.clone()),
            (OP.into(), paste)
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn terminal_operator_adapter_distinguishes_refusal_from_uncertain_delivery() {
    let (_, terminal, request) = fixture();
    let detached = WorkerOps::<FakeWorker>::new(watch::channel(None).1);
    assert_eq!(
        operator(Some(&detached), &terminal, &request).await,
        unavailable()
    );

    let script = rig([
        Answer::Error("unknown_command", "unknown command"),
        Answer::Error("op_failed", "lost backend reply"),
        Answer::Wedged,
    ]);
    let ops = WorkerOps::new(watch::channel(Some(script.ops.clone())).1);
    assert_eq!(
        operator(Some(&ops), &terminal, &request).await,
        unavailable()
    );
    assert_eq!(operator(Some(&ops), &terminal, &request).await, unknown());
    assert_eq!(operator(Some(&ops), &terminal, &request).await, unknown());
    assert_eq!(script.worker.ops(), [OP, OP, OP]);

    let closed = rig([]);
    let ops = WorkerOps::new(watch::channel(Some(closed.ops.clone())).1);
    closed.driver.drain().await;
    assert_eq!(operator(Some(&ops), &terminal, &request).await, unknown());
}

#[tokio::test(start_paused = true)]
async fn terminal_operator_adapter_refuses_when_the_exchange_queue_is_full() {
    let (_, terminal, request) = fixture();
    let script = rig([Answer::Wedged]);
    let ops = WorkerOps::new(watch::channel(Some(script.ops.clone())).1);
    let mut in_flight = Box::pin(operator(Some(&ops), &terminal, &request));
    assert!(futures_util::poll!(in_flight.as_mut()).is_pending());
    tokio::task::yield_now().await;
    assert_eq!(script.worker.ops(), [OP]);

    let mut queued = Vec::new();
    for _ in 0..QUEUE_DEPTH {
        let mut write = Box::pin(operator(Some(&ops), &terminal, &request));
        assert!(futures_util::poll!(write.as_mut()).is_pending());
        queued.push(write);
    }
    assert_eq!(
        operator(Some(&ops), &terminal, &request).await,
        unavailable()
    );
    assert_eq!(script.worker.ops(), [OP]);
}

#[tokio::test(start_paused = true)]
async fn terminal_node_adapter_sends_the_write_frame_and_preserves_delivery_stage() {
    let (_, terminal, _) = fixture();
    let db = Pool::build(
        "postgresql://unused@127.0.0.1/unused",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-test-terminal-effects".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )
    .expect("build without connecting");
    let nodes = Arc::new(HubNodes {
        db: Arc::new(db),
        registry: Default::default(),
        timing: Default::default(),
    });
    let (connection, _close, mut commands) = nodes.registry.register(terminal.machine_id);
    assert!(nodes.registry.mark_live(terminal.machine_id, connection));
    let runtime = NodeRuntime(Some(nodes));
    for (kind, wire_kind, reply, expected) in [
        (
            Kind::Text,
            "text",
            json!({"ok": true, "result": {}}),
            Ok(Delivery::Delivered),
        ),
        (
            Kind::Key,
            "key",
            json!({"ok": false, "error": {"code": "blocked", "message": "no bytes", "stage": "none"}}),
            Err(WriteFailure {
                stage: Stage::None,
                code: "blocked".into(),
                detail: "no bytes".into(),
            }),
        ),
        (
            Kind::Input,
            "input",
            json!({"ok": false, "error": {"code": "short_write", "message": "some bytes", "stage": "partial"}}),
            Err(WriteFailure {
                stage: Stage::Partial,
                code: "short_write".into(),
                detail: "some bytes".into(),
            }),
        ),
        (
            Kind::Paste,
            "paste",
            json!({"ok": false, "error": {"code": "lost", "message": "unknown", "stage": null}}),
            Ok(Delivery::Uncertain {
                detail: "lost".into(),
            }),
        ),
    ] {
        let step = Step {
            kind,
            payload: "test data".into(),
            submit: kind == Kind::Text,
        };
        let (outcome, ()) = tokio::join!(runtime.write(&terminal, &step), async {
            let frame = tokio::time::timeout(Duration::from_secs(1), commands.recv())
                .await
                .expect("remote frame deadline")
                .expect("remote write frame");
            let frame = serde_json::to_value(frame).unwrap();
            let request_id = frame["request_id"].as_str().expect("request id");
            assert!(Uuid::parse_str(request_id).is_ok());
            assert_eq!(
                frame,
                json!({"type": "command", "v": CONTRACT_VERSION, "request_id": request_id, "command": "terminal.write", "payload": {"terminal_id": terminal.id, "kind": wire_kind, "data": step.payload, "submit": step.submit}})
            );
            let mut reply = reply;
            reply["type"] = json!("reply");
            reply["v"] = json!(CONTRACT_VERSION);
            reply["request_id"] = json!(request_id);
            commands.resolve(serde_json::from_value(reply).expect("valid node reply"));
        });
        assert_eq!(outcome, expected, "{wire_kind} delivery");
    }
}
