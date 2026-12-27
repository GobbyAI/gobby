use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{
    Attempt, COMPOSED_OP, EXISTING_OP, HubPorts, PendingRead, RereadFailed, attempt,
    completion_delivery, hub_pending, serve_completion,
};
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::WorkerOps;
use crate::lifecycle::worker_ops::tests::{Answer, FakeWorker, Rig, rig};
use anyhow::Result;
use gobby_agents::runs::completion::{
    CompletionDelivery, CompletionHandoff, CompletionRefusal, ComposedResult,
};
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::recovery_step::{RecoveryProgress, RecoverySlot};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::time::sleep;
use uuid::Uuid;

#[path = "completion_delivery_tests/late_reply.rs"]
mod late_reply;
#[path = "completion_delivery_tests/lost_lease.rs"]
mod lost_lease;
#[path = "completion_delivery_tests/native.rs"]
mod native;
pub(crate) use native::recover_session_end_completion;
#[path = "completion_delivery_tests/revoke.rs"]
mod revoke;
#[path = "completion_delivery_tests/revoke_hub.rs"]
mod revoke_hub;

const RUN: Uuid = Uuid::from_u128(0x5101);
const OTHER_RUN: Uuid = Uuid::from_u128(0x5102);

/// Scripted rereads: answers in order, then no rows left; records each run it reads.
#[derive(Clone, Default)]
struct Rereads {
    answers: Arc<Mutex<VecDeque<Result<i64, RereadFailed>>>>,
    calls: Arc<Mutex<Vec<Uuid>>>,
}

impl Rereads {
    fn answering(answers: impl IntoIterator<Item = Result<i64, RereadFailed>>) -> Self {
        let rereads = Self::default();
        rereads.answers.lock().unwrap().extend(answers);
        rereads
    }

    /// The scripted reread, beside a revoke that succeeds.
    fn read(&self) -> HubPorts {
        let rereads = self.clone();
        HubPorts {
            pool: None,
            pending: Arc::new(move |run_id| {
                let rereads = rereads.clone();
                Box::pin(async move {
                    rereads.calls.lock().unwrap().push(run_id);
                    let answer = rereads.answers.lock().unwrap().pop_front();
                    answer.unwrap_or(Ok(0))
                })
            }),
            revoke: Arc::new(|_| Box::pin(async { Ok(()) })),
        }
    }

    fn calls(&self) -> Vec<Uuid> {
        self.calls.lock().unwrap().clone()
    }
}

/// Progress whose current spawn has passed the completion subscriber recovery slot.
fn recovered() -> RecoveryProgress {
    let progress = RecoveryProgress::new();
    progress.begin_spawn(1);
    progress.publish(1, RecoverySlot::CompletionSubscriberRecovery);
    progress
}

fn attached(worker: &Rig) -> WorkerOps<FakeWorker> {
    WorkerOps::new(watch::channel(Some(worker.ops.clone())).1)
}

fn existing(run_id: Uuid) -> CompletionHandoff {
    CompletionHandoff::Existing {
        run_id,
        message: Some(format!("Agent {run_id} failed")),
    }
}

pub(crate) async fn attempt_for_worker_test<C: WorkerChannel + Send + 'static>(
    ops: &WorkerOps<C>,
    pending: &PendingRead,
    composed: bool,
) -> bool {
    let run_id = Uuid::from_u128(4);
    let handoff = if composed {
        CompletionHandoff::Composed {
            run_id,
            result: None,
            message: "Agent completed".to_owned(),
        }
    } else {
        existing(run_id)
    };
    match attempt(ops, pending, &handoff, None).await {
        Attempt::Settled => true,
        Attempt::Dropped | Attempt::Exhausted(_) | Attempt::Retry | Attempt::Late { .. } => false,
    }
}

fn existing_frame(run_id: Uuid) -> (String, Value) {
    (
        EXISTING_OP.to_owned(),
        json!({"run_id": run_id.to_string(), "message": format!("Agent {run_id} failed")}),
    )
}

#[tokio::test(start_paused = true)]
async fn an_existing_handoff_calls_its_op_and_an_empty_reread_acknowledges_it() {
    let worker = rig([Answer::Reply(json!(true))]);
    let rereads = Rereads::answering([Ok(0)]);
    let (delivery, _stop) = completion_delivery(attached(&worker), rereads.read(), recovered());

    assert_eq!(delivery.deliver_completion(existing(RUN)).await, Ok(()));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(worker.worker.frames(), vec![existing_frame(RUN)]);
    assert_eq!(rereads.calls(), vec![RUN]);

    sleep(Duration::from_secs(12)).await;
    assert_eq!(
        worker.worker.frames().len(),
        1,
        "an acknowledged run is not called again"
    );
    assert_eq!(rereads.calls().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_retained_row_brings_one_more_call_after_five_seconds() {
    let worker = rig([Answer::Reply(json!(true)), Answer::Reply(json!(true))]);
    let rereads = Rereads::answering([Ok(1), Ok(0)]);
    let (delivery, _stop) = completion_delivery(attached(&worker), rereads.read(), recovered());

    assert_eq!(delivery.deliver_completion(existing(RUN)).await, Ok(()));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(worker.worker.frames().len(), 1);
    sleep(Duration::from_secs(3)).await;
    assert_eq!(
        worker.worker.frames().len(),
        1,
        "no call before five seconds"
    );
    sleep(Duration::from_secs(2)).await;
    assert_eq!(
        worker.worker.frames(),
        vec![existing_frame(RUN), existing_frame(RUN)]
    );

    sleep(Duration::from_secs(12)).await;
    assert_eq!(worker.worker.frames().len(), 2);
    assert_eq!(rereads.calls(), vec![RUN, RUN]);
}

#[tokio::test(start_paused = true)]
async fn a_completion_retry_keeps_the_authority_captured_at_admission() -> Result<()> {
    // test-quality: allow SLEEP_IN_TEST -- start_paused advances virtual retry time only
    use gobby_core::write_fence::WriteFence;

    let mut crossed_authority = Vec::new();
    for handoff in [
        existing(RUN),
        CompletionHandoff::Composed {
            run_id: RUN,
            result: None,
            message: "Agent completed".to_owned(),
        },
    ] {
        let worker = rig([Answer::Reply(json!(true)), Answer::Reply(json!(true))]);
        let rereads = Rereads::answering([Ok(1), Ok(0)]);
        let lease_pool = pool("postgresql://unused@127.0.0.1/unused")?;
        lease_pool.rebind_fence(WriteFence::new("completion-retry-fixture", 1));
        let ports = HubPorts {
            pool: Some(Arc::clone(&lease_pool)),
            ..rereads.read()
        };
        let (delivery, stop) = completion_delivery(attached(&worker), ports, recovered());

        assert_eq!(delivery.deliver_completion(handoff).await, Ok(()));
        sleep(Duration::from_secs(1)).await;
        let initial_frames = worker.worker.frames();
        assert_eq!(initial_frames.len(), 1);
        assert_eq!(rereads.calls(), [RUN]);

        lease_pool.rebind_fence(WriteFence::new("completion-retry-replacement", 2));
        sleep(Duration::from_secs(6)).await;

        let frames = worker.worker.frames();
        let calls = rereads.calls();
        if frames != initial_frames || calls != [RUN] {
            crossed_authority.push((initial_frames, frames, calls));
        }
        stop.stop().await;
    }
    assert!(
        crossed_authority.is_empty(),
        "stale completions dispatched or settled: {crossed_authority:?}"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_false_reply_drops_the_run_with_no_reread_and_no_retry() {
    let worker = rig([Answer::Reply(json!(false))]);
    let rereads = Rereads::answering([Ok(1)]);
    let (delivery, _stop) = completion_delivery(attached(&worker), rereads.read(), recovered());

    assert_eq!(delivery.deliver_completion(existing(RUN)).await, Ok(()));
    sleep(Duration::from_secs(12)).await;
    assert_eq!(worker.worker.frames(), vec![existing_frame(RUN)]);
    assert_eq!(rereads.calls(), Vec::<Uuid>::new());
}

#[tokio::test(start_paused = true)]
async fn a_lost_reply_is_settled_by_the_reread_alone() {
    let worker = rig([Answer::Lost]);
    let rereads = Rereads::answering([Ok(0)]);
    let (delivery, _stop) = completion_delivery(attached(&worker), rereads.read(), recovered());

    assert_eq!(delivery.deliver_completion(existing(RUN)).await, Ok(()));
    sleep(Duration::from_secs(12)).await;
    assert_eq!(worker.worker.frames(), vec![existing_frame(RUN)]);
    assert_eq!(rereads.calls(), vec![RUN], "one reread, and no blind retry");
}

#[tokio::test(start_paused = true)]
async fn a_failed_reread_keeps_the_run() {
    let worker = rig([Answer::Reply(json!(true)), Answer::Reply(json!(true))]);
    let rereads = Rereads::answering([Err(RereadFailed), Ok(0)]);
    let (delivery, _stop) = completion_delivery(attached(&worker), rereads.read(), recovered());

    assert_eq!(delivery.deliver_completion(existing(RUN)).await, Ok(()));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(worker.worker.frames().len(), 1);
    sleep(Duration::from_millis(5_500)).await;
    assert_eq!(
        worker.worker.frames().len(),
        2,
        "the kept run is called again"
    );

    sleep(Duration::from_secs(12)).await;
    assert_eq!(worker.worker.frames().len(), 2);
    assert_eq!(rereads.calls(), vec![RUN, RUN]);
}

#[tokio::test(start_paused = true)]
async fn a_failed_call_keeps_the_run_with_no_reread() {
    let worker = rig([
        Answer::Error("op_failed", "delivery raised"),
        Answer::Reply(json!(true)),
    ]);
    let rereads = Rereads::answering([Ok(0)]);
    let (delivery, _stop) = completion_delivery(attached(&worker), rereads.read(), recovered());

    assert_eq!(delivery.deliver_completion(existing(RUN)).await, Ok(()));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(worker.worker.frames().len(), 1);
    assert_eq!(
        rereads.calls(),
        Vec::<Uuid>::new(),
        "a failed call is not reread"
    );
    sleep(Duration::from_millis(5_500)).await;
    assert_eq!(worker.worker.frames().len(), 2);
    assert_eq!(rereads.calls(), vec![RUN]);

    sleep(Duration::from_secs(12)).await;
    assert_eq!(worker.worker.frames().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_run_waits_for_a_serving_worker() {
    let worker = rig([Answer::Reply(json!(true))]);
    let (current, ops) = watch::channel(None);
    let rereads = Rereads::answering([Ok(0)]);
    let (delivery, _stop) = completion_delivery(WorkerOps::new(ops), rereads.read(), recovered());

    assert_eq!(delivery.deliver_completion(existing(RUN)).await, Ok(()));
    sleep(Duration::from_secs(12)).await;
    assert_eq!(
        rereads.calls(),
        Vec::<Uuid>::new(),
        "no worker served the call"
    );

    current.send_replace(Some(worker.ops.clone()));
    sleep(Duration::from_secs(6)).await;
    assert_eq!(worker.worker.frames(), vec![existing_frame(RUN)]);
    assert_eq!(rereads.calls(), vec![RUN]);
}

#[tokio::test(start_paused = true)]
async fn a_composed_handoff_calls_the_composed_op_with_its_result() {
    let worker = rig([Answer::Reply(Value::Null), Answer::Reply(Value::Null)]);
    let rereads = Rereads::answering([Ok(0), Ok(0)]);
    let (delivery, _stop) = completion_delivery(attached(&worker), rereads.read(), recovered());
    let result = ComposedResult {
        status: "success".to_owned(),
        run_id: RUN,
        dirty_paths: Some(Vec::new()),
        terminal_reason: None,
        incomplete_step: None,
        remediation: None,
        signoff_message: Some("fixture signoff".to_owned()),
        error: None,
    };

    let composed = CompletionHandoff::Composed {
        run_id: RUN,
        result: Some(result),
        message: format!("Agent {RUN} completed"),
    };
    assert_eq!(delivery.deliver_completion(composed).await, Ok(()));
    sleep(Duration::from_secs(1)).await;
    let bare = CompletionHandoff::Composed {
        run_id: OTHER_RUN,
        result: None,
        message: format!("Agent {OTHER_RUN} completed"),
    };
    assert_eq!(delivery.deliver_completion(bare).await, Ok(()));
    sleep(Duration::from_secs(1)).await;

    assert_eq!(
        worker.worker.frames(),
        vec![
            (
                COMPOSED_OP.to_owned(),
                json!({
                    "run_id": RUN.to_string(),
                    "result": {
                        "status": "success",
                        "run_id": RUN.to_string(),
                        "dirty_paths": [],
                        "signoff_message": "fixture signoff",
                    },
                    "message": format!("Agent {RUN} completed"),
                }),
            ),
            (
                COMPOSED_OP.to_owned(),
                json!({
                    "run_id": OTHER_RUN.to_string(),
                    "result": null,
                    "message": format!("Agent {OTHER_RUN} completed"),
                }),
            ),
        ]
    );
    assert_eq!(rereads.calls(), vec![RUN, OTHER_RUN]);
}

#[tokio::test(start_paused = true)]
async fn nothing_is_called_before_completion_subscriber_recovery() {
    let worker = rig([Answer::Reply(json!(true))]);
    let rereads = Rereads::answering([Ok(0)]);
    let progress = RecoveryProgress::new();
    progress.begin_spawn(1);
    progress.publish(1, RecoverySlot::AgentRunReconciliation);
    let (delivery, _stop) =
        completion_delivery(attached(&worker), rereads.read(), progress.clone());

    assert_eq!(delivery.deliver_completion(existing(RUN)).await, Ok(()));
    sleep(Duration::from_secs(12)).await;
    assert_eq!(
        worker.worker.frames().len(),
        0,
        "recovery has not redelivered yet"
    );

    progress.publish(1, RecoverySlot::CompletionSubscriberRecovery);
    sleep(Duration::from_secs(1)).await;
    assert_eq!(worker.worker.frames(), vec![existing_frame(RUN)]);
}

#[tokio::test(start_paused = true)]
async fn a_stopped_deliverer_refuses_with_admission_closed() {
    let worker = rig([Answer::Reply(json!(true))]);
    let rereads = Rereads::answering([Ok(0)]);
    let (delivery, stop) = completion_delivery(attached(&worker), rereads.read(), recovered());

    assert_eq!(delivery.deliver_completion(existing(RUN)).await, Ok(()));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(worker.worker.frames().len(), 1);

    stop.stop().await;
    assert_eq!(
        delivery.deliver_completion(existing(OTHER_RUN)).await,
        Err(CompletionRefusal::AdmissionClosed)
    );
    sleep(Duration::from_secs(12)).await;
    assert_eq!(worker.worker.frames().len(), 1);
}

fn pool(url: &str) -> Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-completion-delivery-test".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?))
}

async fn subscribers_database() -> Result<(RunDatabase, Arc<Pool>)> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = tokio::task::spawn_blocking(move || {
        let identity = schema_identity();
        start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )
    })
    .await??;
    let pool = pool(database.url())?;
    Ok((database, pool))
}

#[tokio::test]
async fn the_hub_reread_counts_only_the_runs_own_rows() -> Result<()> {
    let (_database, pool) = subscribers_database().await?;
    let client = pool.get().await?;
    for (run_id, session) in [(RUN, 0x6101_u128), (RUN, 0x6102), (OTHER_RUN, 0x6103)] {
        client
            .execute(
                "INSERT INTO completion_subscribers (completion_id, session_id) VALUES ($1, $2)",
                &[&run_id, &Uuid::from_u128(session)],
            )
            .await?;
    }
    drop(client);

    let pending = hub_pending(Arc::clone(&pool));
    assert_eq!(pending(RUN).await, Ok(2));
    assert_eq!(pending(OTHER_RUN).await, Ok(1));
    assert_eq!(pending(Uuid::from_u128(0x5199)).await, Ok(0));
    Ok(())
}

/// The handle serve put in `extensions`, read as a family reads it.
fn served_handle(extensions: Extensions) -> Option<Arc<Arc<dyn CompletionDelivery>>> {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home: std::path::PathBuf::new(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    })
    .extension::<Arc<dyn CompletionDelivery>>()
}

/// Worker ops with no generation attached, so every call answers that nothing is serving.
fn detached() -> WorkerOps<FakeWorker> {
    WorkerOps::new(watch::channel(None).1)
}

#[tokio::test(start_paused = true)]
async fn the_served_handle_admits_a_handoff() {
    let mut extensions = Extensions::new();
    let _stop = serve_completion(
        &mut extensions,
        detached(),
        Rereads::default().read(),
        recovered(),
    );

    let admitted = match served_handle(extensions) {
        Some(delivery) => Some(delivery.deliver_completion(existing(RUN)).await),
        None => None,
    };

    assert!(
        matches!(admitted, Some(Ok(()))),
        "served hand-off: {admitted:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn the_served_handle_refuses_after_the_stop() {
    let mut extensions = Extensions::new();
    let stop = serve_completion(
        &mut extensions,
        detached(),
        Rereads::default().read(),
        recovered(),
    );
    let served = served_handle(extensions);
    stop.stop().await;

    let refused = match served {
        Some(delivery) => Some(delivery.deliver_completion(existing(RUN)).await),
        None => None,
    };

    assert!(
        matches!(refused, Some(Err(CompletionRefusal::AdmissionClosed))),
        "hand-off after the stop: {refused:?}"
    );
}
