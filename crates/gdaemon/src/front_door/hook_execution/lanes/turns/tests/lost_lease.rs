//! A turn composer op whose lease is lost: no frame, and no retry for a worker that never comes.

use super::*;
use crate::lifecycle::worker_ops::tests::{Loss, call_around_loss, leased_pool};

fn composer_over(
    pool: Arc<Pool>,
    current: watch::Receiver<Option<crate::lifecycle::worker_ops::WorkerOpClient<FakeWorker>>>,
) -> WorkerTurnComposer<FakeWorker> {
    WorkerTurnComposer::new(
        pool,
        WorkerOps::new(current),
        Arc::new(|_| {}),
        Arc::new(|| None),
    )
}

#[tokio::test(start_paused = true)]
async fn a_composer_op_sends_no_frame_after_the_lease_is_lost() -> Result<()> {
    for loss in [None].into_iter().chain(Loss::ALL.map(Some)) {
        let rig = rig([Answer::Held(Value::Null), Answer::Reply(json!(true))]);
        let (pool, fence) = leased_pool();
        let current = watch::channel(Some(rig.ops.clone())).1;
        let composer = composer_over(Arc::clone(&pool), current);

        let call = composer.submitted(binding()?, at(5));
        let (answer, sent) = call_around_loss(&rig, (&pool, &fence), loss, call).await;

        answer?;
        assert_eq!(
            sent.len(),
            usize::from(loss.is_none()),
            "{loss:?}: {sent:?}"
        );
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_provider_limit_hold_stops_waiting_for_a_worker_once_the_lease_is_lost() -> Result<()> {
    let rig = rig([Answer::Reply(json!(true))]);
    let (pool, fence) = leased_pool();
    let (attach, current) = watch::channel(None);
    let composer = composer_over(pool, current);
    let started = tokio::time::Instant::now();
    let lose = async {
        tokio::time::sleep(Duration::from_millis(220)).await;
        fence.mark_lost();
        tokio::time::sleep(Duration::from_millis(200)).await;
        attach.send_replace(Some(rig.ops.clone()));
    };
    let hold = async {
        composer
            .hold(binding()?, BlockReason::ProviderLimit)
            .await?;
        anyhow::Ok(started.elapsed())
    };

    let (waited, ()) = tokio::join!(hold, lose);

    assert!(rig.worker.frames().is_empty(), "a later worker got the op");
    let waited = waited?;
    assert!(waited < Duration::from_millis(400), "waited {waited:?}");
    Ok(())
}
