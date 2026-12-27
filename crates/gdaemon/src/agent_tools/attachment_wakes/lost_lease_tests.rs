//! A live wake whose lease is lost before its frame: the seat is not typed into, and the sender is
//! told.

use anyhow::ensure;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::PoolSettings;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::WriteFence;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use tokio::sync::watch;
use uuid::Uuid;

use super::*;
use crate::lifecycle::worker_ops::tests::{
    Answer, FakeWorker, Loss, Rig, behind_a_full_queue, call_around_loss, call_behind_a_full_queue,
    call_blocked_on, call_ops, fill_queue, leased_pool, rig, settle,
};

const SESSION: Uuid = Uuid::from_u128(0x2724_2000_0000_4000_8000_0000_0000_0001);
const JOB: Uuid = Uuid::from_u128(0x2724_2000_0000_4000_8000_0000_0000_0002);

fn submitted() -> Answer {
    Answer::Reply(json!({"status": "submitted", "job_id": JOB}))
}

fn delivered() -> Answer {
    Answer::Reply(json!({
        "status": "complete",
        "outcomes": [{"session_id": SESSION, "delivered": true}],
    }))
}

#[tokio::test(start_paused = true)]
async fn a_live_or_notice_wake_sends_no_frame_after_the_lease_is_lost() {
    for notice in [false, true] {
        for loss in [None].into_iter().chain(Loss::ALL.map(Some)) {
            let rig = rig([Answer::Held(Value::Null), submitted(), delivered()]);
            let (pool, fence) = leased_pool();
            let wake = WorkerWake {
                pool: Arc::clone(&pool),
                worker_ops: WorkerOps::new(watch::channel(Some(rig.ops.clone())).1),
                notice,
            };

            let recipients = [SESSION];
            let call = wake.dispatch_live(&recipients);
            let (woken, sent) = call_around_loss(&rig, (&pool, &fence), loss, call).await;

            if loss.is_none() {
                assert_eq!(woken.map(|outcomes| outcomes.len()), Ok(1));
                assert_eq!(sent.len(), 2, "a submit and a poll: {sent:?}");
            } else {
                assert_eq!(sent, Vec::<String>::new(), "{loss:?}, notice {notice}");
                assert_eq!(woken, Err("wake_dispatch_unavailable"));
            }
        }
    }
}

/// The notice form and the plain form of a wake, with the frames each sends.
const WAKE_OPS: [(bool, [&str; 2]); 2] = [
    (true, ["submit_notice_wakes", "poll_live_wakes"]),
    (false, ["submit_live_wakes", "poll_live_wakes"]),
];

fn wake_on(rig: &Rig, notice: bool) -> WorkerWake<FakeWorker> {
    WorkerWake {
        pool: leased_pool().0,
        worker_ops: WorkerOps::new(watch::channel(Some(rig.ops.clone())).1),
        notice,
    }
}

/// DAEMON BACK sends the notice form, right after the restart that fills the queue.
#[tokio::test(start_paused = true)]
async fn attached_seats_are_woken_once_after_daemon_back() {
    for (notice, frames) in WAKE_OPS {
        let rig = rig(behind_a_full_queue([submitted(), delivered()]));
        let wake = wake_on(&rig, notice);

        let recipients = [SESSION];
        let call = wake.dispatch_live(&recipients);
        let (woken, sent) = call_behind_a_full_queue(&rig, || {}, call).await;

        assert_eq!(
            woken.map(|outcomes| outcomes.len()),
            Ok(1),
            "notice {notice}"
        );
        assert_eq!(sent, frames, "notice {notice}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_wake_without_a_place_is_refused_within_its_budget() {
    for (notice, _) in WAKE_OPS {
        let rig = rig([Answer::Held(Value::Null)]);
        let wake = wake_on(&rig, notice);
        fill_queue(&rig).await;
        let start = Instant::now();

        let woken = wake.dispatch_live(&[SESSION]).await;

        assert_eq!(woken, Err("wake_dispatch_unavailable"), "notice {notice}");
        assert_eq!(start.elapsed(), Duration::from_secs(1), "notice {notice}");
        rig.worker.release();
        settle().await;
        assert_eq!(call_ops(&rig), Vec::<String>::new(), "notice {notice}");
    }
}

/// The wake is already sent, so a refused poll would report a delivered wake as unknown.
#[tokio::test(start_paused = true)]
async fn a_wake_whose_poll_meets_a_full_queue_still_learns_its_outcome() {
    for (notice, [submit, poll]) in WAKE_OPS {
        let mut answers = vec![submitted(), Answer::Reply(json!({"status": "pending"}))];
        answers.extend(behind_a_full_queue([delivered()]));
        let rig = rig(answers);
        let wake = wake_on(&rig, notice);

        // The second poll starts 200 ms after the first.
        let busy = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            fill_queue(&rig).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
            rig.worker.release();
        };
        let recipients = [SESSION];
        let (woken, ()) = tokio::join!(wake.dispatch_live(&recipients), busy);

        assert_eq!(
            woken,
            Ok(vec![json!({"session_id": SESSION, "delivered": true})]),
            "notice {notice}"
        );
        assert_eq!(call_ops(&rig), [submit, poll, poll], "notice {notice}");
    }
}

fn database() -> anyhow::Result<RunDatabase> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let owner = Uuid::from_u128(0x2724_2000_0000_4000_8000_0000_0000_0003);
    connect_readwrite_without_grant(database.url())?.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash) VALUES
            ('{owner}', 'live-wake@example.invalid', 'Fixture', 'unused');
         INSERT INTO machines (id, owner_user_id) VALUES ('{owner}', '{owner}');
         INSERT INTO projects (id, name) VALUES ('{owner}', 'live-wake-fixture');
         INSERT INTO sessions
            (id, external_id, machine_id, source, project_id, status, session_type, created_at)
         VALUES ('{SESSION}', 'live-wake', '{owner}', 'claude', '{owner}', 'idle', 'terminal',
                 now());"
    ))?;
    Ok(database)
}

/// The lease is lost, and the pool then revoked, while the wake reads its recipients.
#[test]
fn a_wake_keeps_the_lease_it_started_under() -> anyhow::Result<()> {
    let database = database()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    for lost in [false, true] {
        runtime.block_on(async {
            let fence = WriteFence::new("livewakefixture1", 1);
            let pool = Arc::new(
                Pool::build(
                    database.url(),
                    PoolSettings {
                        max_size: 3,
                        application_name: "gobby-gdaemon-live-wake-test".into(),
                        acquire_timeout: Duration::from_secs(5),
                    },
                )?
                .with_fence(fence.clone()),
            );
            let rig = rig([submitted(), delivered()]);
            let wake = WorkerWake {
                pool: Arc::clone(&pool),
                worker_ops: WorkerOps::new(watch::channel(Some(rig.ops.clone())).1),
                notice: false,
            };
            let messages = [Message {
                id: JOB,
                from_session: SESSION,
                to_session: SESSION,
                content: "fixture".into(),
                priority: "normal".into(),
                sent_at: chrono::Utc::now(),
                message_type: "message".into(),
                metadata: None,
                delivered_at: None,
            }];

            let lose = || {
                if lost {
                    fence.mark_lost();
                    pool.revoke_fence();
                }
            };
            let outcomes = call_blocked_on(&pool, "sessions", lose, wake.dispatch(&messages))
                .await?
                .map_err(|error| anyhow::anyhow!("the wake answers: {error:?}"))?;

            assert_eq!(outcomes[0].delivered, !lost);
            let frames = rig.worker.frames().len();
            assert_eq!(frames, if lost { 0 } else { 2 }, "lost {lost}");
            anyhow::Ok(())
        })?;
    }
    Ok(())
}
