use std::time::Duration;

use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::Extensions;
use gobby_terminals::composer_ledger::{ComposerLedger, ComposerRead};
use tokio::sync::Mutex;

use super::*;
use crate::state_services::tests::terminal_process_with;

fn context() -> Result<FamilyContext> {
    let mut extensions = Extensions::new();
    extensions.insert(NativeComposerLedger::default());
    Ok(terminal_process_with(RouteBackend::Native, extensions)?.ctx)
}

fn options(home: &Path) -> HostOptions {
    HostOptions {
        gobby_home: Some(home.to_owned()),
        socket_dir: home.to_owned(),
        health_interval: Duration::from_secs(1),
        ..HostOptions::default()
    }
}

#[tokio::test]
async fn composer_owner_stop_withholds_old_delivery_proof() -> Result<()> {
    for drop_without_stop in [false, true] {
        let home = tempfile::tempdir()?;
        let ctx = context()?;
        let owner = ComposerOwner::start(&ctx, home.path(), &options(home.path())).await?;
        let slot = ctx.extension::<NativeComposerLedger>().unwrap();
        let mut ledger = slot.0.lock().await;
        ledger.record_spawn("fixture", "epoch");
        assert_eq!(ledger.read_for_delivery("fixture"), ComposerRead::Empty);
        // Hold the ledger lock across synchronous Drop to exercise a reader
        // that was already using the shared ledger when the owner was closed.
        if drop_without_stop {
            drop(owner);
            assert_ne!(ledger.read_for_delivery("fixture"), ComposerRead::Empty);
        } else {
            drop(ledger);
            owner.stop().await;
            assert_ne!(
                slot.0.lock().await.read_for_delivery("fixture"),
                ComposerRead::Empty
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn composer_owner_waits_for_a_retiring_generation() -> Result<()> {
    let home = tempfile::tempdir()?;
    let ctx = context()?;
    let retired =
        ComposerSaver::acquire(home.path(), Arc::new(Mutex::new(ComposerLedger::default())))
            .await?;
    let options = options(home.path());
    let mut next = std::pin::pin!(ComposerOwner::start(&ctx, home.path(), &options));
    tokio::select! {
        result = &mut next => anyhow::bail!(
            "successor resolved while predecessor still owned the path: {}",
            result.err().map_or_else(|| "acquired".into(), |error| format!("{error:#}"))
        ),
        () = tokio::time::sleep(Duration::from_millis(100)) => {},
    }
    retired.close();
    let successor = tokio::time::timeout(Duration::from_secs(2), next).await??;
    successor.stop().await;
    Ok(())
}
