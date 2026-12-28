//! A hook that is running when the lease is lost. The epoch is unchanged and no teardown has run,
//! so only the mark on the lease's fence can refuse its next write.

use super::*;

#[test]
fn a_lost_lease_answers_a_retry_and_keeps_the_hook_for_redelivery() {
    let runtime = runtime();
    let hub = Hub::open(&runtime);
    let home = Home::new(Some(HUB_MACHINE_ID));
    runtime.block_on(async {
        let hook = FencedHook::new(&hub, [Act::Swallow, Act::Plain]);
        let door = Arc::new(hub.door(&home.path, &hook, 5.0));
        let id = "n-1767225600000-fence-carry-lost";

        let request = post(&door, id);
        hook.wait_started().await;
        hub.fence.mark_lost();
        hook.open();
        let first = ended(request).await;
        let released = marker(&home, id).await;
        let at_loss = hub.written().await;
        hub.reacquire(2).await;
        let second = ended(post(&door, id)).await;

        assert_eq!(
            at_loss,
            written(&[("1-before", 1)]),
            "the first write committed before the loss, the second is refused after it"
        );
        assert_eq!(first, retry("authority_ended"));
        assert_eq!(released, None, "the claim is released");
        assert_eq!(second, allowed());
        assert_eq!(hook.runs(), 2, "the redelivery ran the hook again");
        assert_eq!(
            hub.written().await,
            written(&[("1-before", 1), ("2-before", 2)])
        );
    });
}

#[test]
fn a_hook_admitted_before_the_loss_cannot_open_its_first_write_after_it() {
    let runtime = runtime();
    let hub = Hub::open(&runtime);
    let home = Home::new(Some(HUB_MACHINE_ID));
    runtime.block_on(async {
        let hook = FencedHook::new(&hub, [Act::WriteLate]);
        let door = Arc::new(hub.door(&home.path, &hook, 5.0));
        let id = "n-1767225600000-fence-carry-late";

        let request = post(&door, id);
        hook.wait_started().await;
        hub.fence.mark_lost();
        hook.open();
        let answer = ended(request).await;

        assert_eq!(hub.written().await, written(&[]));
        assert_eq!(answer, retry("authority_ended"));
        assert_eq!(marker(&home, id).await, None, "the claim is released");
    });
}

#[test]
fn a_live_decision_under_a_lost_lease_answers_a_retry_without_a_verdict() {
    let runtime = runtime();
    let hub = Hub::open(&runtime);
    let home = Home::new(Some(HUB_MACHINE_ID));
    runtime.block_on(async {
        let hook = FencedHook::new(&hub, [Act::BlockOnError]);
        let door = Arc::new(hub.door(&home.path, &hook, 5.0));

        let request = decide(&door, "7c1f0a52-93d4-4be6-8a27-1f6e0d5b9c34");
        hook.wait_started().await;
        hub.fence.mark_lost();
        hook.open();

        let mut expected = retry("authority_ended");
        expected["verdict"] = Value::Null;
        assert_eq!(ended(request).await, expected);
    });
}
