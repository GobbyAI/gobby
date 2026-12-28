//! Exercise the short worker exchanges through their caller entry points.

use std::sync::atomic::AtomicUsize;

use gobby_core::{postgres_pool::PoolSettings, write_fence::WriteFence};
use uuid::Uuid;

use super::*;
use crate::admin_lifecycle::{
    bindings::{WorkerNotices, WorkerStartProof},
    ports::{Notice, NoticePort, StartProofPort},
};
use crate::agent_tools::attachment_wakes::dispatch_live_wakes;
use crate::completion_delivery::{COMPOSED_OP, EXISTING_OP, PendingRead, attempt_for_worker_test};
use crate::hook_handlers::composer::worker_compact::schedule_for_worker_test;
use crate::hook_resume_finalize::finalize_for_worker_test;

#[derive(Clone, Copy, Debug)]
enum Caller {
    ProofBegin,
    ProofPoll,
    Back,
    WakeSubmit,
    WakePoll,
    Compact,
    Finalize,
    ExistingCompletion,
    ComposedCompletion,
}

const WRITERS: [Caller; 6] = [
    Caller::Back,
    Caller::WakeSubmit,
    Caller::Compact,
    Caller::Finalize,
    Caller::ExistingCompletion,
    Caller::ComposedCompletion,
];

impl Caller {
    fn frames(self) -> &'static [&'static str] {
        match self {
            Self::ProofBegin => &["restart_start_proof"],
            Self::ProofPoll => &["restart_start_proof", "restart_start_proof"],
            Self::Back => &["restart_notice"],
            Self::WakeSubmit => &["submit_live_wakes"],
            Self::WakePoll => &["submit_live_wakes", "poll_live_wakes"],
            Self::Compact => &["consume_and_schedule_handoff_compact_continuation"],
            Self::Finalize => &["finalize_resume_handoff"],
            Self::ExistingCompletion => &[EXISTING_OP],
            Self::ComposedCompletion => &[COMPOSED_OP],
        }
    }

    fn prefix(self) -> Option<Answer> {
        match self {
            Self::ProofPoll => Some(Answer::Reply(json!({"proof_id": "proof"}))),
            Self::WakePoll => Some(Answer::Reply(
                json!({"status": "submitted", "job_id": Uuid::from_u128(2)}),
            )),
            _ => None,
        }
    }

    fn deadline(self) -> Duration {
        match self {
            Self::ProofBegin | Self::WakeSubmit | Self::WakePoll => Duration::from_secs(1),
            Self::ProofPoll => Duration::from_millis(1250),
            Self::Back | Self::Compact | Self::Finalize => Duration::from_secs(5),
            Self::ExistingCompletion | Self::ComposedCompletion => Duration::from_secs(30),
        }
    }

    async fn call(self, ops: &WorkerOps<FakeWorker>, pool: &Pool, pending: &PendingRead) {
        match self {
            Self::ProofBegin | Self::ProofPoll => {
                let result = WorkerStartProof::new(ops.clone()).refusal().await;
                assert!(matches!(result, Ok(Some(_))), "{self:?}: {result:?}");
            }
            Self::Back => {
                WorkerNotices::new(ops.clone())
                    .send(Notice::Back, Instant::now() + self.deadline())
                    .await;
            }
            Self::WakeSubmit | Self::WakePoll => {
                let result = dispatch_live_wakes(ops, &[Uuid::from_u128(1)], false).await;
                assert!(result.is_err(), "{self:?}: {result:?}");
            }
            Self::Compact => {
                assert!(
                    schedule_for_worker_test(pool, ops).await.is_err(),
                    "{self:?}"
                );
            }
            Self::Finalize => {
                assert!(
                    finalize_for_worker_test(pool, ops).await.is_err(),
                    "{self:?}"
                );
            }
            Self::ExistingCompletion | Self::ComposedCompletion => {
                let composed = matches!(self, Self::ComposedCompletion);
                assert!(
                    !attempt_for_worker_test(ops, pending, composed).await,
                    "{self:?}"
                );
            }
        }
    }
}

fn authority() -> (Pool, WriteFence) {
    let fence = WriteFence::new("short-worker-test", 1);
    let pool = Pool::build(
        "postgresql://unused@127.0.0.1/unused",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-test-short-worker".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )
    .expect("build a pool without connecting")
    .with_fence(fence.clone());
    (pool, fence)
}

fn pending_reads() -> (PendingRead, Arc<AtomicUsize>) {
    let reads = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&reads);
    let pending: PendingRead = Arc::new(move |_| {
        let counter = Arc::clone(&counter);
        Box::pin(async move {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(1)
        })
    });
    (pending, reads)
}

#[tokio::test(start_paused = true)]
async fn each_short_caller_leaves_one_late_frame_and_the_next_reply() {
    let mut retired = Vec::new();
    for caller in [Caller::ProofBegin, Caller::ProofPoll, Caller::WakePoll]
        .into_iter()
        .chain(WRITERS)
    {
        let mut rig = rig(caller
            .prefix()
            .into_iter()
            .chain([Answer::Held(json!(true)), Answer::Reply(json!("next"))]));
        let (_attached, current) = watch::channel(Some(rig.ops.clone()));
        let ops = WorkerOps::new(current);
        let (pool, _fence) = authority();
        let (pending, _reads) = pending_reads();
        let start = Instant::now();

        caller.call(&ops, &pool, &pending).await;

        let elapsed = start.elapsed();
        let deadline = caller.deadline();
        assert!(
            (deadline..=deadline + Duration::from_millis(1)).contains(&elapsed),
            "{caller:?} elapsed {elapsed:?} instead of {deadline:?}"
        );
        assert_eq!(rig.worker.ops(), caller.frames(), "{caller:?}");
        rig.worker.release();
        assert_eq!(
            ops.invoke(PROBE_OP, json!({}), Instant::now() + FAR).await,
            Ok(json!("next")),
            "{caller:?}"
        );
        assert_eq!(
            rig.worker.ops(),
            [caller.frames(), &[PROBE_OP]].concat(),
            "{caller:?}"
        );
        if let Ok(signal) = rig.retires.try_recv() {
            retired.push((caller, signal.generation));
        }
    }
    assert!(retired.is_empty(), "short deadlines retired {retired:?}");
}

#[tokio::test(start_paused = true)]
async fn a_wedged_short_caller_retires_its_worker_at_60_seconds() {
    let mut rig = rig([Answer::Wedged]);
    let (_attached, current) = watch::channel(Some(rig.ops.clone()));
    let ops = WorkerOps::new(current);
    let (pool, _fence) = authority();
    let (pending, _reads) = pending_reads();
    let start = Instant::now();

    Caller::Back.call(&ops, &pool, &pending).await;
    assert_eq!(start.elapsed(), Caller::Back.deadline());
    assert_eq!(rig.worker.ops(), Caller::Back.frames());
    let retire = tokio::time::timeout_at(start + Duration::from_secs(61), rig.retires.recv())
        .await
        .expect("retirement by exchange bound")
        .expect("retirement signal");

    assert_eq!(retire.generation, GENERATION);
    assert_eq!(start.elapsed(), Duration::from_secs(60));
}

async fn reject_stale_queued_writers(change: impl Fn(&Pool, &WriteFence)) {
    let mut stale = Vec::new();
    for caller in WRITERS {
        let rig = rig([Answer::Held(json!(true)), Answer::Reply(json!(true))]);
        let (_attached, current) = watch::channel(Some(rig.ops.clone()));
        let ops = WorkerOps::new(current);
        let (pool, fence) = authority();
        let (pending, reads) = pending_reads();
        let preceding = rig
            .ops
            .invoke_composer(ComposerOp::OpenWait, json!({}), Instant::now() + NEAR)
            .await;
        assert_eq!(
            preceding,
            Err((OpError::Deadline, "deadline_after_frame")),
            "{caller:?}"
        );
        let frames = rig.worker.ops();
        assert_eq!(frames, [ComposerOp::OpenWait.name()], "{caller:?}");
        let ops = ops.under_lease(&pool);
        let mut queued = std::pin::pin!(caller.call(&ops, &pool, &pending));
        assert!(futures_util::poll!(&mut queued).is_pending(), "{caller:?}");
        assert_eq!(rig.queued_requests(), 1, "{caller:?}");
        assert_eq!(rig.worker.ops(), frames, "{caller:?}");

        change(&pool, &fence);
        rig.worker.release();
        queued.await;

        let after = rig.worker.ops();
        let reread = reads.load(Ordering::SeqCst);
        if after != frames || reread != 0 {
            stale.push((caller, after, reread));
        }
    }
    assert!(
        stale.is_empty(),
        "stale queued calls wrote or settled: {stale:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn each_short_writer_refuses_queued_work_after_lease_loss() {
    // test-quality: allow NO_ASSERTION -- reject_stale_queued_writers asserts all frames and reads
    reject_stale_queued_writers(|_, fence| fence.mark_lost()).await;
}

#[tokio::test(start_paused = true)]
async fn each_short_writer_refuses_queued_work_after_lease_replacement() {
    // test-quality: allow NO_ASSERTION -- reject_stale_queued_writers asserts all frames and reads
    reject_stale_queued_writers(|pool, _| {
        pool.rebind_fence(WriteFence::new("short-worker-test-replacement", 2));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn stale_begin_does_not_replace_a_running_start_proof() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused advances the virtual proof poll clock only
    let rig = rig([
        Answer::Reply(json!({"proof_id": "older"})),
        Answer::Held(json!({"done": false})),
        Answer::Reply(json!({"done": true, "refusal": null})),
    ]);
    let (_attached, current) = watch::channel(Some(rig.ops.clone()));
    let ops = WorkerOps::new(current);
    let (pool, fence) = authority();
    let older_proof = WorkerStartProof::new(ops.clone());
    let mut older = std::pin::pin!(older_proof.refusal());
    let older_poll_written = async {
        tokio::time::timeout(Duration::from_secs(1), async {
            while rig.worker.frames().len() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("older proof wrote a poll");
    };
    tokio::select! {
        () = older_poll_written => {}
        answer = &mut older => panic!("older proof returned before the held poll: {answer:?}"),
    }
    let before = rig.worker.frames();
    let older_ticket = json!({"action": "poll", "proof_id": "older"});
    assert_eq!(before[1].1, older_ticket);

    let stale_proof = WorkerStartProof::new(ops).with_pool(std::sync::Arc::new(pool));
    let mut stale = std::pin::pin!(stale_proof.refusal());
    assert!(futures_util::poll!(&mut stale).is_pending());
    assert_eq!(rig.queued_requests(), 1);
    fence.mark_lost();
    rig.worker.release();
    assert_ne!(stale.await, Ok(None), "stale begin should refuse");

    assert_eq!(
        rig.worker.frames(),
        before,
        "stale begin replaced the older proof"
    );
    assert_eq!(older.await, Ok(None), "the older ticket still completes");
    assert_eq!(rig.worker.frames()[2].1, older_ticket);
}
