//! A completion whose lease is lost before its frame: nothing is sent, and the run waits for the
//! next lease.

use gobby_core::write_fence::WriteFence;

use super::*;
use crate::completion_delivery::RETRY;
use crate::lifecycle::worker_ops::tests::{Loss, call_around_loss};

#[tokio::test(start_paused = true)]
async fn a_completion_refused_for_a_lost_lease_is_sent_once_under_the_next_lease() {
    for loss in Loss::ALL {
        let worker = rig([
            Answer::Held(Value::Null),
            Answer::Reply(json!(true)),
            Answer::Reply(json!(true)),
        ]);
        let rereads = Rereads::answering([Ok(0)]);
        let (pool, fence) = leased_pool();
        let ports = HubPorts {
            pool: Arc::clone(&pool),
            ..rereads.read()
        };
        let (delivery, _stop) = completion_delivery(attached(&worker), ports, recovered());

        let (accepted, sent) = call_around_loss(&worker, (&pool, &fence), Some(loss), async {
            let accepted = delivery.deliver_completion(existing(RUN)).await;
            sleep(Duration::from_secs(1)).await;
            accepted
        })
        .await;

        assert_eq!(accepted, Ok(()));
        assert_eq!(sent, Vec::<String>::new(), "{loss:?}");
        assert_eq!(
            rereads.calls(),
            Vec::<uuid::Uuid>::new(),
            "{loss:?}: the run stays kept"
        );

        pool.rebind_fence(WriteFence::new("workeropsfixture", 2));
        sleep(3 * RETRY).await;
        assert_eq!(
            worker.worker.frames().split_off(1),
            vec![existing_frame(RUN)],
            "{loss:?}"
        );
        assert_eq!(rereads.calls(), vec![RUN], "{loss:?}");
    }
}
