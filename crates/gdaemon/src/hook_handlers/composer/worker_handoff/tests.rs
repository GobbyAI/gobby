use std::{
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use gobby_core::{
    postgres_pool::{Pool, PoolSettings},
    write_fence::WriteFence,
};
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_workflows::event::{HookEvent, HookEventType};
use serde_json::{Value, json};
use tokio::{sync::watch, time::Instant};
use tracing::Level;
use tracing_subscriber::{Registry, layer::SubscriberExt};
use uuid::Uuid;

use super::{HOP_DEADLINE, HOP_FAILED_WARNING, OwnedWorkerHandoff, WorkerOpsHandoff};
use crate::front_door::hook_execution::lanes::WorkerHandoff;
use crate::hook_handlers::{composer::provider_recovery::WakeBinding, test_support::event};
use crate::lifecycle::worker_ops::{
    ComposerOp, HANDOFF_DELIVERY_OP, OpError, WorkerOpClient, WorkerOps,
    tests::{
        Answer, FakeWorker, Loss, Rig, behind_a_full_queue, call_around_loss,
        call_behind_a_full_queue, call_ops, fill_queue, leased_pool, rig, rig_at, settle,
    },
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
    worker: FakeWorker,
    ops: WorkerOps<FakeWorker>,
    attached: watch::Sender<Option<WorkerOpClient<FakeWorker>>>,
    rig: Rig,
    pool: Arc<Pool>,
    fence: WriteFence,
}

fn harness(answers: impl IntoIterator<Item = Answer>) -> Harness {
    let rig = rig(answers);
    let (attached, current) = watch::channel(Some(rig.ops.clone()));
    let (fence, pool) = delivery_lease();
    Harness {
        worker: rig.worker.clone(),
        ops: WorkerOps::new(current),
        attached,
        rig,
        pool: Arc::new(pool),
        fence,
    }
}

impl Harness {
    fn hop(&self) -> WorkerOpsHandoff<'_, FakeWorker> {
        WorkerOpsHandoff {
            worker: &self.ops,
            pool: &self.pool,
            deadline: Instant::now() + Duration::from_secs(30),
        }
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

    h.hop().after_tool(binding(), &delivery).await;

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

    h.hop().after_tool(binding(), &bare).await;
    h.hop().after_tool(binding(), &text).await;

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

    h.hop().after_tool(binding(), &delivery).await;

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
    let handoff = h.hop();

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
    let handoff = h.hop();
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

    h.hop().stop(binding()).await;
    h.hop().stop(binding()).await;

    assert_eq!(
        h.worker.frames(),
        vec![frame("stop", no_tool()), frame("stop", no_tool())]
    );
}

#[tokio::test(start_paused = true)]
async fn a_late_handoff_reply_keeps_the_generation_serving() {
    let mut h = harness([Answer::Held(json!(true)), Answer::Reply(json!("next"))]);
    let start = Instant::now();

    h.hop().stop(binding()).await;
    assert_eq!(start.elapsed(), HOP_DEADLINE);
    assert_eq!(h.worker.frames(), [frame("stop", no_tool())]);

    h.worker.release();
    let reply = h
        .ops
        .invoke("probe.next", json!({}), Instant::now() + HOP_DEADLINE)
        .await;
    assert_eq!(reply, Ok(json!("next")), "the same worker answers again");
    assert!(h.rig.retires.try_recv().is_err());
    assert_eq!(h.worker.ops(), [HANDOFF_DELIVERY_OP, "probe.next"]);
}

#[tokio::test(start_paused = true)]
async fn retrying_an_unanswered_handoff_hop_sends_no_second_delivery() {
    let h = harness([Answer::Held(json!(true)), Answer::Reply(json!("next"))]);
    h.hop().stop(binding()).await;
    assert_eq!(h.worker.frames(), [frame("stop", no_tool())]);

    let port = h.hop();
    let mut retry = std::pin::pin!(port.stop(binding()));
    let first_poll = futures_util::poll!(&mut retry);
    h.worker.release();
    if first_poll.is_pending() {
        retry.await;
    }
    let next = h
        .ops
        .invoke("probe.next", json!({}), Instant::now() + HOP_DEADLINE)
        .await;

    assert_eq!(h.worker.ops(), [HANDOFF_DELIVERY_OP, "probe.next"]);
    assert_eq!(next, Ok(json!("next")), "the one late delivery finished");
}

#[tokio::test(start_paused = true)]
async fn retrying_a_handoff_that_expired_in_the_queue_can_write() {
    let h = harness([Answer::Held(json!("probe")), Answer::Reply(json!(true))]);
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut occupied = std::pin::pin!(h.ops.invoke("probe.held", json!({}), deadline));
    assert!(futures_util::poll!(&mut occupied).is_pending());
    tokio::task::yield_now().await;
    assert_eq!(h.worker.ops(), ["probe.held"]);

    h.hop().stop(binding()).await;
    assert_eq!(h.worker.ops(), ["probe.held"]);
    let port = h.hop();
    let mut retry = std::pin::pin!(port.stop(binding()));
    assert!(futures_util::poll!(&mut retry).is_pending());
    h.worker.release();
    assert_eq!(occupied.await, Ok(json!("probe")));
    retry.await;

    assert_eq!(h.worker.ops(), ["probe.held", HANDOFF_DELIVERY_OP]);
}

#[tokio::test(start_paused = true)]
async fn an_unanswered_handoff_does_not_swallow_distinct_hops() {
    for scenario in ["another session", "another entry", "different tool result"] {
        let h = harness([Answer::Held(json!(true)), Answer::Reply(json!(true))]);
        let port = h.hop();
        let first = if scenario == "different tool result" {
            port.after_tool(
                binding(),
                &after_tool_event(json!({"attempt_id": "first"}), None),
            )
            .await;
            frame("after_tool", handoff_tool("first"))
        } else {
            port.stop(binding()).await;
            frame("stop", no_tool())
        };
        assert_eq!(h.worker.frames().as_slice(), std::slice::from_ref(&first));

        let mut distinct = std::pin::pin!(async {
            match scenario {
                "another session" => {
                    port.stop(WakeBinding {
                        session: Uuid::from_u128(26908),
                        ..binding()
                    })
                    .await;
                    let mut expected = frame("stop", no_tool());
                    expected.1["session_id"] = json!(Uuid::from_u128(26908));
                    expected
                }
                "another entry" => {
                    port.compact_boundary(binding()).await;
                    frame("compact_boundary", no_tool())
                }
                _ => {
                    port.after_tool(
                        binding(),
                        &after_tool_event(json!({"attempt_id": "second"}), None),
                    )
                    .await;
                    frame("after_tool", handoff_tool("second"))
                }
            }
        });
        let result = futures_util::poll!(&mut distinct);
        h.worker.release();
        let expected = match result {
            std::task::Poll::Ready(expected) => expected,
            std::task::Poll::Pending => distinct.await,
        };
        assert_eq!(h.worker.frames(), [first, expected], "{scenario}");
    }
}

fn handoff_tool(attempt_id: &str) -> [Value; 4] {
    [
        json!("gobby-sessions"),
        json!("set_handoff"),
        json!({"attempt_id": attempt_id}),
        json!({}),
    ]
}

#[tokio::test(start_paused = true)]
async fn an_unanswered_handoff_retires_its_generation_at_60_seconds() {
    let mut h = harness([Answer::Wedged]);
    let start = Instant::now();
    let generation = h.rig.ops.generation();

    h.hop().stop(binding()).await;
    assert_eq!(start.elapsed(), HOP_DEADLINE);
    assert_eq!(h.worker.frames(), [frame("stop", no_tool())]);
    let retire = tokio::time::timeout_at(start + Duration::from_secs(61), h.rig.retires.recv())
        .await
        .expect("retirement by the exchange bound")
        .expect("retirement signal");

    assert_eq!(start.elapsed(), Duration::from_secs(60));
    assert_eq!(retire.generation, generation);
}

#[tokio::test(start_paused = true)]
async fn a_handoff_can_be_retried_on_the_replacement_generation() {
    let mut h = harness([Answer::Wedged]);
    let start = Instant::now();

    h.hop().stop(binding()).await;
    let retirement = tokio::time::timeout_at(start + Duration::from_secs(61), h.rig.retires.recv())
        .await
        .expect("retirement by the exchange bound")
        .expect("retirement signal");
    let replacement = rig_at(retirement.generation + 1, [Answer::Reply(json!(true))]);
    h.attached.send_replace(Some(replacement.ops.clone()));

    h.hop().stop(binding()).await;

    assert_eq!(h.worker.frames(), [frame("stop", no_tool())]);
    assert_eq!(replacement.worker.frames(), [frame("stop", no_tool())]);
}

fn delivery_lease() -> (WriteFence, Pool) {
    let fence = WriteFence::new("worker-handoff-test", 1);
    let pool = Pool::build(
        "postgresql://unused@127.0.0.1/unused",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-test-handoff-lease".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )
    .expect("build without connecting")
    .with_fence(fence.clone());
    (fence, pool)
}

#[tokio::test(start_paused = true)]
async fn a_handoff_under_a_lost_lease_sends_no_frame() {
    let h = harness([Answer::Reply(json!(true))]);
    let capture = h.pool.capture_fence();
    h.fence.mark_lost();

    capture.scope(h.hop().stop(binding())).await;

    assert!(h.worker.frames().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_handoff_without_scoped_authority_checks_the_hub_lease() {
    let h = harness([Answer::Reply(json!(true))]);
    h.fence.mark_lost();

    h.hop().stop(binding()).await;

    assert!(h.worker.frames().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_queued_handoff_rechecks_its_lease_before_writing() {
    let h = harness([Answer::Held(json!("probe")), Answer::Reply(json!(true))]);
    let capture = h.pool.capture_fence();
    let first = h
        .rig
        .ops
        .invoke_composer(
            ComposerOp::OpenWait,
            json!({}),
            Instant::now() + HOP_DEADLINE,
        )
        .await;
    assert_eq!(first, Err((OpError::Deadline, "deadline_after_frame")));
    let preceding = h.worker.ops();
    assert_eq!(preceding.len(), 1, "the timed-out frame is on the wire");
    let port = h.hop();
    let mut queued = std::pin::pin!(capture.scope(port.stop(binding())));
    assert!(futures_util::poll!(&mut queued).is_pending());

    h.fence.mark_lost();
    h.worker.release();
    queued.await;

    assert_eq!(h.worker.ops(), preceding);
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

        h.hop().compact_boundary(binding()).await;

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

        h.hop().codex_compact_watch(binding()).await;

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

#[tokio::test(start_paused = true)]
async fn each_hop_waits_for_a_place_and_sends_one_frame() {
    for entry in [
        "after_tool",
        "stop",
        "compact_boundary",
        "codex_compact_watch",
    ] {
        let h = harness(behind_a_full_queue([Answer::Reply(json!(true))]));
        let port = h.hop();
        let delivery = after_tool_event(json!({}), None);
        let call = async {
            match entry {
                "after_tool" => port.after_tool(binding(), &delivery).await,
                "stop" => port.stop(binding()).await,
                "compact_boundary" => port.compact_boundary(binding()).await,
                _ => port.codex_compact_watch(binding()).await,
            }
        };

        let ((), sent) = call_behind_a_full_queue(&h.rig, || {}, call).await;

        assert_eq!(sent, [HANDOFF_DELIVERY_OP], "{entry}");
        let (_, params) = h.worker.frames().pop().expect("the hop's frame");
        assert_eq!(params["entry"], entry);
    }
}

#[tokio::test(start_paused = true)]
async fn a_hop_whose_lease_or_worker_ends_while_it_waits_sends_no_frame() {
    for stop in [false, true] {
        let h = harness(behind_a_full_queue([]));
        let end = || {
            if stop {
                h.rig.stop.set();
            } else {
                h.fence.mark_lost();
            }
        };

        let ((), sent) = call_behind_a_full_queue(&h.rig, end, h.hop().stop(binding())).await;

        assert_eq!(sent, Vec::<String>::new(), "stop {stop}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_hop_that_waited_and_then_misses_its_deadline_sends_no_second_frame() {
    let h = harness(behind_a_full_queue([Answer::Held(json!(true))]));
    let start = Instant::now();

    let call = async {
        h.hop().stop(binding()).await;
        start.elapsed()
    };
    let (elapsed, sent) = call_behind_a_full_queue(&h.rig, || {}, call).await;

    assert_eq!(elapsed, HOP_DEADLINE);
    assert_eq!(sent, [HANDOFF_DELIVERY_OP]);
}

/// The hook answer waits no longer than before, and the log names what was given up.
#[tokio::test(start_paused = true)]
async fn a_hop_without_a_place_ends_at_its_deadline_with_one_warning() {
    let h = harness([Answer::Held(Value::Null)]);
    let records = Records::default();
    let _logs = tracing::subscriber::set_default(Registry::default().with(records.clone()));
    fill_queue(&h.rig).await;
    let start = Instant::now();

    h.hop().stop(binding()).await;

    assert_eq!(start.elapsed(), HOP_DEADLINE);
    h.worker.release();
    settle().await;
    assert_eq!(call_ops(&h.rig), Vec::<String>::new());
    let class = "class=\"queue_full\"".to_owned();
    let mut given_up = records.all();
    given_up.retain(|(level, fields)| {
        *level == Level::WARN && (fields.contains(&class) || fields.contains(&hop_target()))
    });
    assert_eq!(given_up.len(), 1, "{given_up:?}");
    let op = format!("op={HANDOFF_DELIVERY_OP:?}");
    assert!(given_up[0].1.contains(&class), "{given_up:?}");
    assert!(given_up[0].1.contains(&op), "{given_up:?}");
}
