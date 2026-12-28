//! A completion whose lease is lost before its frame: this process discards the hand-off and sends
//! only one admitted under the next lease. The stored result stays, and the recovery of the next
//! worker start delivers it from the subscriber rows.

use gobby_core::write_fence::WriteFence;

use super::*;
use crate::completion_delivery::{COMPOSED_OP, RETRY};
use crate::lifecycle::worker_ops::tests::{Loss, call_around_loss, leased_pool};

#[tokio::test(start_paused = true)]
async fn a_completion_refused_for_a_lost_lease_is_sent_only_when_admitted_again() {
    for loss in Loss::ALL {
        let frames = refusal_then_fresh(loss, existing(RUN)).await;
        assert_eq!(frames, vec![existing_frame(RUN)], "{loss:?}");
        let frames = refusal_then_fresh(
            loss,
            CompletionHandoff::Composed {
                run_id: RUN,
                result: None,
                message: "Agent completed".into(),
            },
        )
        .await;
        assert_eq!(
            frames,
            vec![(
                COMPOSED_OP.to_owned(),
                json!({"run_id": RUN, "result": null, "message": "Agent completed"}),
            )],
            "{loss:?}"
        );
    }
}

async fn refusal_then_fresh(loss: Loss, handoff: CompletionHandoff) -> Vec<(String, Value)> {
    // test-quality: allow SLEEP_IN_TEST -- start_paused advances virtual retry time only
    let worker = rig([
        Answer::Held(Value::Null),
        Answer::Reply(json!(true)),
        Answer::Reply(json!(true)),
    ]);
    let rereads = Rereads::answering([Ok(0)]);
    let (pool, fence) = leased_pool();
    let ports = HubPorts {
        pool: Some(Arc::clone(&pool)),
        ..rereads.read()
    };
    let (delivery, _stop) = completion_delivery(attached(&worker), ports, recovered());

    let (accepted, sent) = call_around_loss(&worker, (&pool, &fence), Some(loss), async {
        let accepted = delivery.deliver_completion(handoff.clone()).await;
        sleep(Duration::from_secs(1)).await;
        accepted
    })
    .await;

    assert_eq!(accepted, Ok(()));
    assert_eq!(sent, Vec::<String>::new(), "{loss:?}");

    pool.rebind_fence(WriteFence::new("workeropsfixture", 2));
    sleep(3 * RETRY).await;
    assert_eq!(
        worker.worker.frames().split_off(1),
        Vec::<(String, Value)>::new(),
        "{loss:?}: the old hand-off was sent under the next lease"
    );
    assert_eq!(rereads.calls(), Vec::<Uuid>::new(), "{loss:?}");

    assert_eq!(delivery.deliver_completion(handoff).await, Ok(()));
    sleep(3 * RETRY).await;
    assert_eq!(rereads.calls(), vec![RUN], "{loss:?}");
    worker.worker.frames().split_off(1)
}
