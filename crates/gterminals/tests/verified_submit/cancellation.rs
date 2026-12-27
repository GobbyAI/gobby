use gobby_terminals::composer_ledger::{BlockReason, ComposerLedger, ComposerRead};
use tokio::sync::Mutex as AsyncMutex;

use super::*;

#[derive(Default)]
struct ParkedReceipt {
    accepted: Notify,
    finish: Notify,
    writes: Mutex<Vec<Step>>,
}

impl Runtime for ParkedReceipt {
    fn write<'a>(
        &'a self,
        _: &'a Terminal,
        _: &'a Step,
    ) -> BoxFuture<'a, Result<Delivery, WriteFailure>> {
        panic!("verified paste dropped its receipt ledger");
    }

    fn write_with_composer<'a>(
        &'a self,
        terminal: &'a Terminal,
        step: &'a Step,
        ledger: Option<Arc<AsyncMutex<ComposerLedger>>>,
    ) -> BoxFuture<'a, Result<Delivery, WriteFailure>> {
        Box::pin(async move {
            self.writes
                .lock()
                .expect("fixture writes")
                .push(step.clone());
            self.accepted.notify_one();
            self.finish.notified().await;
            ledger
                .expect("verified receipt ledger")
                .lock()
                .await
                .block(&terminal.id.to_string(), BlockReason::Gap);
            Ok(Delivery::Uncertain {
                detail: "fixture receipt lost".into(),
            })
        })
    }
}

struct ReceiptGuard(Arc<AsyncMutex<ComposerLedger>>);

impl VerifiedWriteGuard for ReceiptGuard {
    fn allows<'a>(&'a self, _: &'a Terminal, _: VerifiedWrite) -> BoxFuture<'a, bool> {
        Box::pin(async { true })
    }

    fn composer_ledger(&self) -> Option<Arc<AsyncMutex<ComposerLedger>>> {
        Some(Arc::clone(&self.0))
    }
}

#[tokio::test]
async fn cancelled_shared_submit_holds_the_writer_through_receipt_settlement() -> anyhow::Result<()>
{
    let (_hub, _, probe, pool, leases, _events) = fixture_with_registry(
        ComposerState::Empty,
        ComposerState::Empty,
        Delivery::Delivered,
    )
    .await?;
    let terminal_id = probe.terminal_id;
    let runtime = Arc::new(ParkedReceipt::default());
    let coordinator = Arc::new(Coordinator::new(
        pool,
        leases,
        Runtimes {
            native: Some(runtime.clone()),
        },
    ));
    let mut ledger = ComposerLedger::default();
    ledger.record_spawn(&terminal_id.to_string(), "verified-submit-fixture");
    let ledger = Arc::new(AsyncMutex::new(ledger));
    let guard = ReceiptGuard(Arc::clone(&ledger));
    let pending = tokio::spawn({
        let coordinator = Arc::clone(&coordinator);
        let probe = Arc::clone(&probe);
        async move {
            let lease = coordinator.lock_verified_submit_shared(terminal_id).await;
            lease
                .submit(request(terminal_id, TEXT), &*probe, Some(&guard))
                .await
        }
    });
    timeout(Duration::from_secs(5), runtime.accepted.notified()).await?;
    pending.abort();
    assert!(pending.await.unwrap_err().is_cancelled());

    let mut next = Box::pin(coordinator.lock_verified_submit_shared(terminal_id));
    assert!(
        poll!(next.as_mut()).is_pending(),
        "cancellation released the terminal writer before receipt settlement"
    );
    runtime.finish.notify_one();
    let lease = timeout(Duration::from_secs(5), next).await?;
    assert_eq!(
        ledger.lock().await.read(&terminal_id.to_string()),
        ComposerRead::Blocked(BlockReason::Gap)
    );
    let retry = lease
        .submit(request(terminal_id, TEXT), &*probe, None)
        .await?;
    assert_eq!(retry, VerifiedSubmitOutcome::Unverified);
    assert_eq!(
        *runtime.writes.lock().expect("fixture writes"),
        [Step {
            kind: Kind::Text,
            payload: TEXT.into(),
            submit: false,
        }]
    );
    Ok(())
}
