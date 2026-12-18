use std::time::Duration;

use chrono::Utc;
use tokio::sync::oneshot::error::TryRecvError;
use tokio::time::timeout;

use super::*;

fn binding() -> BoundaryBinding {
    BoundaryBinding {
        session_id: Uuid::new_v4(),
        machine_id: Uuid::new_v4(),
        project_id: Some(Uuid::new_v4()),
        source: "claude".to_owned(),
        external_id: "provider-thread".to_owned(),
        process: Some(TerminalProcess {
            terminal_id: Uuid::new_v4(),
            pid: 100,
            started_at: 1.25,
        }),
    }
}

fn claim(binding: &BoundaryBinding) -> Arc<DeliveryClaim> {
    Arc::new(DeliveryClaim {
        session_id: binding.session_id,
        handoff_id: Uuid::new_v4(),
        attempt_id: Uuid::new_v4().simple().to_string(),
        dispatch_owner: Uuid::new_v4(),
        dispatch_started_at: Utc::now(),
        reclaimed_dispatch_started_at: None,
    })
}

#[tokio::test]
async fn receipt_requires_unique_submitted_binding() -> anyhow::Result<()> {
    let registry = BoundaryRegistry::default();
    let first = binding();
    let first_claim = claim(&first);
    let mut confirmed = registry
        .register(first.clone(), first_claim.clone())
        .await
        .expect("register the admitted attempt");
    let mut next = first.clone();
    next.session_id = Uuid::new_v4();
    next.external_id = "continuation-thread".to_owned();

    let unexpected = |_, _| async { unreachable!("an unproven boundary must not write a receipt") };
    assert!(
        !registry
            .notify::<anyhow::Error, _>(&next, unexpected)
            .await?
    );
    assert!(registry.arm(&first_claim).await);
    let mut stale = next.clone();
    stale.process.as_mut().unwrap().started_at += 0.01;
    assert!(
        !registry
            .notify::<anyhow::Error, _>(&stale, unexpected)
            .await?
    );
    let mut foreign = next.clone();
    foreign.process.as_mut().unwrap().terminal_id = Uuid::new_v4();
    assert!(
        !registry
            .notify::<anyhow::Error, _>(&foreign, unexpected)
            .await?
    );

    let second_claim = claim(&next);
    let _second = registry
        .register(next.clone(), second_claim.clone())
        .await
        .expect("register the second admitted attempt");
    assert!(registry.arm(&second_claim).await);
    assert!(
        !registry
            .notify::<anyhow::Error, _>(&next, unexpected)
            .await?
    );
    assert_eq!(confirmed.try_recv(), Err(TryRecvError::Empty));
    assert_eq!(
        registry.unregister(&second_claim).await,
        Unregister::Unconfirmed
    );

    assert!(
        registry
            .notify(&next, |matching, continuation| async move {
                assert_eq!(matching.handoff_id, first_claim.handoff_id);
                assert_eq!(continuation, next.session_id);
                Ok::<_, anyhow::Error>(true)
            })
            .await?
    );
    assert_eq!(
        timeout(Duration::from_secs(5), confirmed).await??,
        next.session_id
    );
    Ok(())
}

#[tokio::test]
async fn receipt_write_and_timeout_cannot_both_win() -> anyhow::Result<()> {
    let registry = BoundaryRegistry::default();
    let target = binding();
    let claim = claim(&target);
    let mut confirmation = registry
        .register(target.clone(), claim.clone())
        .await
        .expect("register the admitted attempt");
    assert!(registry.arm(&claim).await);
    let (inserted, insertion_visible) = oneshot::channel();
    let (attempted_timeout, timeout_started) = oneshot::channel();
    let write = registry.notify(&target, |_, _| async move {
        inserted.send(()).expect("timeout task awaits the receipt");
        timeout_started.await?;
        Ok::<_, anyhow::Error>(true)
    });
    let unregister = async {
        insertion_visible.await?;
        assert_eq!(confirmation.try_recv(), Err(TryRecvError::Empty));
        attempted_timeout
            .send(())
            .expect("receipt write is in progress");
        Ok::<_, anyhow::Error>(registry.unregister(&claim).await)
    };
    let (written, result) = timeout(Duration::from_secs(5), async {
        tokio::join!(write, unregister)
    })
    .await?;
    assert!(written?);
    assert_eq!(result?, Unregister::Confirmed);
    assert_eq!(
        timeout(Duration::from_secs(5), confirmation).await??,
        target.session_id
    );
    Ok(())
}
