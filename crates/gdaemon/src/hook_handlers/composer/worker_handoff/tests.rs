use std::{
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use gobby_core::postgres_pool::Pool;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_workflows::event::{HookEvent, HookEventType};
use serde_json::{Value, json};
use tokio::{sync::watch, time::Instant};
use tracing::Level;
use tracing_subscriber::{Registry, layer::SubscriberExt};
use uuid::Uuid;

use super::{HANDOFF_DELIVERY_OP, HOP_FAILED_WARNING, OwnedWorkerHandoff, WorkerOpsHandoff};
use crate::front_door::hook_execution::lanes::WorkerHandoff;
use crate::hook_handlers::{composer::provider_recovery::WakeBinding, test_support::event};
use crate::lifecycle::worker_ops::{
    WorkerOpClient, WorkerOps,
    tests::{Answer, FakeWorker, Loss, Rig, call_around_loss, leased_pool, rig},
};

const SESSION: Uuid = Uuid::from_u128(26905);
const MACHINE: Uuid = Uuid::from_u128(26906);
const PROJECT: Uuid = Uuid::from_u128(26907);
const EXTERNAL: &str = "settled-provider-session";
const SECRET: &str = "worker body with private-session-detail";

fn binding() -> WakeBinding<'static> {
    WakeBinding {
        session: SESSION,
        scope: HookMutationScope {
            machine_id: MACHINE,
            project_id: PROJECT,
        },
        source: "claude",
        external_id: EXTERNAL,
    }
}

/// The frame every hop sends: the admitted identity plus the entry's own fields.
fn frame(entry: &str, tool: [Value; 4]) -> (String, Value) {
    let [mcp_server, mcp_tool, tool_output, tool_outcome] = tool;
    (
        HANDOFF_DELIVERY_OP.into(),
        json!({
            "entry": entry,
            "session_id": SESSION,
            "machine_id": MACHINE,
            "project_id": PROJECT,
            "source": "claude",
            "external_id": EXTERNAL,
            "mcp_server": mcp_server,
            "mcp_tool": mcp_tool,
            "tool_output": tool_output,
            "tool_outcome": tool_outcome,
        }),
    )
}

fn no_tool() -> [Value; 4] {
    [Value::Null, Value::Null, Value::Null, Value::Null]
}

fn after_tool_event(tool_output: Value, tool_outcome: Option<Value>) -> HookEvent {
    let mut delivery = event(HookEventType::AfterTool);
    delivery
        .data
        .insert("mcp_server".into(), json!("gobby-sessions"));
    delivery
        .data
        .insert("mcp_tool".into(), json!("set_handoff"));
    delivery.data.insert("tool_output".into(), tool_output);
    delivery.data.insert(
        "tool_input".into(),
        json!({"current_state": "not forwarded"}),
    );
    if let Some(outcome) = tool_outcome {
        delivery.data.insert("tool_outcome".into(), outcome);
    }
    delivery
}

struct Harness {
    pool: Arc<Pool>,
    worker: FakeWorker,
    ops: WorkerOps<FakeWorker>,
    _attached: watch::Sender<Option<WorkerOpClient<FakeWorker>>>,
    _rig: Rig,
}

fn harness(answers: impl IntoIterator<Item = Answer>) -> Harness {
    let rig = rig(answers);
    let (attached, current) = watch::channel(Some(rig.ops.clone()));
    Harness {
        pool: leased_pool().0,
        worker: rig.worker.clone(),
        ops: WorkerOps::new(current),
        _attached: attached,
        _rig: rig,
    }
}

fn hop(harness: &Harness) -> WorkerOpsHandoff<'_, FakeWorker> {
    WorkerOpsHandoff {
        pool: &harness.pool,
        worker: &harness.ops,
        deadline: Instant::now() + Duration::from_secs(30),
    }
}

#[tokio::test(start_paused = true)]
async fn after_tool_forwards_only_what_the_python_classifier_reads() {
    let h = harness([Answer::Reply(json!(true))]);
    let delivery = after_tool_event(
        json!({
            "success": true,
            "result": {
                "handoff_staged": true,
                "delivery_pending": true,
                "session_id": SESSION,
                "attempt_id": "a".repeat(32),
                "clear_session": false,
                "handoff": {"current_state": "private handoff text"},
                "message": "not forwarded",
            },
            "meta": "not forwarded",
        }),
        Some(json!({"status": "succeeded", "exit_code": 0, "provenance": "fixture", "extra": 1})),
    );

    hop(&h).after_tool(binding(), &delivery).await;

    assert_eq!(
        h.worker.frames(),
        vec![frame(
            "after_tool",
            [
                json!("gobby-sessions"),
                json!("set_handoff"),
                json!({
                    "success": true,
                    "result": {
                        "handoff_staged": true,
                        "delivery_pending": true,
                        "session_id": SESSION,
                        "attempt_id": "a".repeat(32),
                        "clear_session": false,
                    },
                }),
                json!({"status": "succeeded", "exit_code": 0, "provenance": "fixture"}),
            ],
        )]
    );
}

#[tokio::test(start_paused = true)]
async fn after_tool_projects_a_bare_result_and_a_non_object_output() {
    let h = harness([Answer::Reply(json!(false)), Answer::Reply(json!(false))]);
    let bare = after_tool_event(
        json!({"handoff_staged": true, "delivery_pending": true, "attempt_id": "b", "noise": 1}),
        None,
    );
    let text = after_tool_event(json!("plain text output"), Some(json!("succeeded")));

    hop(&h).after_tool(binding(), &bare).await;
    hop(&h).after_tool(binding(), &text).await;

    let tool = |output: Value| {
        [
            json!("gobby-sessions"),
            json!("set_handoff"),
            output,
            json!({}),
        ]
    };
    assert_eq!(
        h.worker.frames(),
        vec![
            frame(
                "after_tool",
                tool(json!({"handoff_staged": true, "delivery_pending": true, "attempt_id": "b"})),
            ),
            frame("after_tool", tool(Value::Null)),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn after_tool_without_tool_names_sends_empty_names() {
    let h = harness([Answer::Reply(json!(false))]);
    let delivery = event(HookEventType::AfterTool);

    hop(&h).after_tool(binding(), &delivery).await;

    assert_eq!(
        h.worker.frames(),
        vec![frame(
            "after_tool",
            [json!(""), json!(""), Value::Null, json!({})]
        )]
    );
}

#[tokio::test(start_paused = true)]
async fn each_other_entry_sends_one_frame_with_its_entry_and_no_tool_fields() {
    let h = harness([
        Answer::Reply(json!(true)),
        Answer::Reply(json!(true)),
        Answer::Reply(json!(false)),
    ]);
    let handoff = hop(&h);

    handoff.stop(binding()).await;
    handoff.compact_boundary(binding()).await;
    handoff.codex_compact_watch(binding()).await;

    assert_eq!(
        h.worker.frames(),
        vec![
            frame("stop", no_tool()),
            frame("compact_boundary", no_tool()),
            frame("codex_compact_watch", no_tool()),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn the_lanes_port_sends_each_entry_as_one_hop() {
    let h = harness([
        Answer::Reply(json!(true)),
        Answer::Reply(json!(true)),
        Answer::Reply(json!(true)),
        Answer::Reply(json!(true)),
    ]);
    let handoff = hop(&h);
    let port: &dyn WorkerHandoff = &handoff;
    let delivery = event(HookEventType::AfterTool);

    port.after_tool(binding(), &delivery).await;
    port.stop(binding()).await;
    port.compact_boundary(binding()).await;
    port.codex_compact_watch(binding()).await;

    assert_eq!(
        h.worker.frames(),
        vec![
            frame("after_tool", [json!(""), json!(""), Value::Null, json!({})]),
            frame("stop", no_tool()),
            frame("compact_boundary", no_tool()),
            frame("codex_compact_watch", no_tool()),
        ]
    );
}

/// S-b2 binds the owned port once; a hop long after that still has its whole budget.
#[tokio::test(start_paused = true)]
async fn the_owned_port_takes_each_deadline_when_its_hop_starts() {
    let h = harness([
        Answer::Reply(json!(true)),
        Answer::Reply(json!(true)),
        Answer::Reply(json!(true)),
        Answer::Reply(json!(false)),
    ]);
    let port: Arc<dyn WorkerHandoff> = Arc::new(OwnedWorkerHandoff {
        pool: Arc::clone(&h.pool),
        worker: h.ops.clone(),
    });
    let delivery = event(HookEventType::AfterTool);
    let records = Records::default();
    let _logs = tracing::subscriber::set_default(Registry::default().with(records.clone()));

    tokio::time::advance(Duration::from_secs(60)).await;
    port.after_tool(binding(), &delivery).await;
    port.stop(binding()).await;
    port.compact_boundary(binding()).await;
    port.codex_compact_watch(binding()).await;

    assert_eq!(
        h.worker.frames(),
        vec![
            frame("after_tool", [json!(""), json!(""), Value::Null, json!({})]),
            frame("stop", no_tool()),
            frame("compact_boundary", no_tool()),
            frame("codex_compact_watch", no_tool()),
        ]
    );
    assert!(
        records
            .all()
            .iter()
            .all(|(level, _)| !matches!(*level, Level::WARN | Level::ERROR)),
        "{:?}",
        records.all()
    );
}

#[tokio::test(start_paused = true)]
async fn a_repeated_trigger_sends_again_because_dedup_is_pythons_claim() {
    let h = harness([Answer::Reply(json!(true)), Answer::Reply(json!(false))]);

    hop(&h).stop(binding()).await;
    hop(&h).stop(binding()).await;

    assert_eq!(
        h.worker.frames(),
        vec![frame("stop", no_tool()), frame("stop", no_tool())]
    );
}

/// One captured event: its level, its `target=` and every field as `name=value`.
type Record = (Level, Vec<String>);

/// Every event's level and every field's value, as text.
#[derive(Clone, Default)]
struct Records(Arc<Mutex<Vec<Record>>>);

impl Records {
    fn all(&self) -> Vec<Record> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[derive(Default)]
struct Fields(Vec<String>);

impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push(format!("{}={value:?}", field.name()));
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Records {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut fields = Fields(vec![format!("target={}", event.metadata().target())]);
        event.record(&mut fields);
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((*event.metadata().level(), fields.0));
    }
}

/// The `target=` field of an event this module logs, as opposed to the worker channel
/// under it, which logs its own diagnostics for a lost reply.
fn hop_target() -> String {
    format!("target={}", module_path!().trim_end_matches("::tests"))
}

/// Security 8c: a failed hop returns, logs exactly one fixed warning, never retries,
/// and no logged field carries the worker's error text.
#[tokio::test(start_paused = true)]
async fn a_failed_or_lost_hop_logs_one_fixed_warning_and_never_retries() {
    for answer in [
        Answer::Error("op_failed", SECRET),
        Answer::Lost,
        Answer::Reply(json!({"scheduled": true})),
    ] {
        let h = harness([answer.clone()]);
        let records = Records::default();
        let _logs = tracing::subscriber::set_default(Registry::default().with(records.clone()));

        hop(&h).compact_boundary(binding()).await;

        assert_eq!(
            h.worker.frames(),
            vec![frame("compact_boundary", no_tool())],
            "{answer:?}: one frame, no retry"
        );
        let warnings: Vec<Vec<String>> = records
            .all()
            .into_iter()
            .filter(|(level, fields)| *level == Level::WARN && fields.contains(&hop_target()))
            .map(|(_, fields)| fields)
            .collect();
        assert_eq!(warnings.len(), 1, "{answer:?}: {warnings:?}");
        assert!(
            warnings[0]
                .iter()
                .any(|field| field == &format!("message={HOP_FAILED_WARNING}")),
            "{answer:?}: {warnings:?}"
        );
        for (_, fields) in records.all() {
            for field in fields {
                assert!(!field.contains(SECRET), "{answer:?}: {field}");
                assert!(!field.contains(EXTERNAL), "{answer:?}: {field}");
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_bool_reply_logs_nothing() {
    for reply in [true, false] {
        let h = harness([Answer::Reply(json!(reply))]);
        let records = Records::default();
        let _logs = tracing::subscriber::set_default(Registry::default().with(records.clone()));

        hop(&h).codex_compact_watch(binding()).await;

        assert_eq!(h.worker.frames().len(), 1);
        assert!(
            records
                .all()
                .iter()
                .all(|(level, _)| !matches!(*level, Level::WARN | Level::ERROR)),
            "{:?}",
            records.all()
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_hop_sends_no_frame_after_the_lease_is_lost() {
    for loss in [None].into_iter().chain(Loss::ALL.map(Some)) {
        let rig = rig([Answer::Held(Value::Null), Answer::Reply(json!(true))]);
        let (pool, fence) = leased_pool();
        let port: Arc<dyn WorkerHandoff> = Arc::new(OwnedWorkerHandoff {
            pool: Arc::clone(&pool),
            worker: WorkerOps::new(watch::channel(Some(rig.ops.clone())).1),
        });

        let ((), sent) = call_around_loss(&rig, (&pool, &fence), loss, port.stop(binding())).await;

        let expected: &[&str] = if loss.is_none() {
            &[HANDOFF_DELIVERY_OP]
        } else {
            &[]
        };
        assert_eq!(sent, expected, "{loss:?}");
    }
}
