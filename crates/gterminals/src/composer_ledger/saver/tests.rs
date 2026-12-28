use std::sync::mpsc;

use anyhow::Result;
use tokio::sync::oneshot;

use super::*;
use crate::composer_ledger::{
    BlockReason, ComposerRead, Edit, EditSummary, HostEvent, HostResume, InputEffect,
};

const EPOCH: &str = "fixture-epoch";
const BOUND: Duration = Duration::from_secs(10);
const TERMINAL: &str = "fixture-terminal";
const GAP: ComposerRead = ComposerRead::Blocked(BlockReason::Gap);

pub(super) struct PublicationBarrier {
    entered: oneshot::Sender<()>,
    publication: mpsc::Receiver<()>,
}

impl PublicationBarrier {
    pub(super) fn wait(self) -> io::Result<()> {
        let _ = self.entered.send(());
        self.publication
            .recv_timeout(BOUND)
            .map_err(io::Error::other)
    }
}

fn hold_publication(saver: &ComposerSaver) -> (oneshot::Receiver<()>, mpsc::SyncSender<()>) {
    let (entered, entered_waiter) = oneshot::channel();
    let (publish, publication) = mpsc::sync_channel(1);
    *saver.before_publish.lock().unwrap() = Some(PublicationBarrier {
        entered,
        publication,
    });
    (entered_waiter, publish)
}

async fn set_cursor(saver: &ComposerSaver, seq: u64) {
    saver
        .ledger
        .lock()
        .await
        .observe_host_event(EPOCH, seq, HostEvent::Control, None, 0.0);
}

#[tokio::test]
async fn composer_save_order_keeps_newest_cursor_after_waiter_cancellation() -> Result<()> {
    let home = tempfile::tempdir()?;
    let ledger = Arc::new(Mutex::new(ComposerLedger::default()));
    let saver = ComposerSaver::acquire(home.path(), ledger).await?;
    set_cursor(&saver, 40).await;
    saver.save(true).await?;

    let (captured, publish) = hold_publication(&saver);
    set_cursor(&saver, 41).await;
    {
        let mut older = std::pin::pin!(saver.save(true));
        assert!(
            futures_util::poll!(&mut older).is_pending(),
            "old save is held"
        );
        time::timeout(BOUND, captured).await??;
    }

    set_cursor(&saver, 43).await;
    let mut newer = std::pin::pin!(saver.save(true));
    assert!(futures_util::poll!(&mut newer).is_pending());
    let cursor_before_release = ComposerLedger::load(&saver.path)?
        .host_cursor()
        .map(|(_, seq)| seq);
    publish.send(())?;
    time::timeout(BOUND, newer).await??;

    assert_eq!(
        ComposerLedger::load(&saver.path)?.host_cursor(),
        Some((EPOCH, 43)),
        "a save whose caller was cancelled must not overwrite a newer cursor"
    );
    assert_eq!(
        cursor_before_release,
        Some(40),
        "a second save cannot publish while the captured save remains in flight"
    );
    Ok(())
}

#[tokio::test]
async fn composer_save_shutdown_drains_before_a_successor_can_acquire() -> Result<()> {
    let home = tempfile::tempdir()?;
    let saver =
        ComposerSaver::acquire(home.path(), Arc::new(Mutex::new(ComposerLedger::default())))
            .await?;
    set_cursor(&saver, 41).await;
    let (captured, publish) = hold_publication(&saver);
    {
        let mut old = std::pin::pin!(saver.save(true));
        assert!(futures_util::poll!(&mut old).is_pending());
        time::timeout(BOUND, captured).await??;
    }

    saver.close();
    let mut drain = std::pin::pin!(saver.drained());
    assert!(futures_util::poll!(&mut drain).is_pending());
    let successor_ledger = Arc::new(Mutex::new(ComposerLedger::default()));
    let refused = ComposerSaver::acquire(home.path(), Arc::clone(&successor_ledger)).await;
    assert!(matches!(refused, Err(error) if error.kind() == io::ErrorKind::WouldBlock));
    publish.send(())?;
    time::timeout(BOUND, drain).await?;

    let _successor = ComposerSaver::acquire(home.path(), Arc::clone(&successor_ledger)).await?;
    assert_eq!(
        successor_ledger.lock().await.host_cursor(),
        Some((EPOCH, 41))
    );
    Ok(())
}

async fn guard_without_event(
    acknowledged: bool,
) -> Result<(tempfile::TempDir, Arc<ComposerSaver>)> {
    let home = tempfile::tempdir()?;
    let saver =
        ComposerSaver::acquire(home.path(), Arc::new(Mutex::new(ComposerLedger::default())))
            .await?;
    saver.ledger.lock().await.record_spawn(TERMINAL, EPOCH);
    let guard = saver
        .guard(
            vec![(TERMINAL.into(), EPOCH.into(), 1)],
            Instant::now() + BOUND,
        )
        .await?;
    guard.start(TERMINAL, Some("writer"), 1);
    if acknowledged {
        guard.confirmed(TERMINAL);
    }
    drop(guard);
    assert_eq!(ComposerLedger::load(&saver.path)?.read(TERMINAL), GAP);
    Ok((home, saver))
}

#[tokio::test]
async fn composer_guard_exited_terminal_does_not_reappear_on_disk() -> Result<()> {
    let (_home, saver) = guard_without_event(false).await?;
    saver.ledger.lock().await.observe_host_event(
        EPOCH,
        1,
        HostEvent::Exited {
            terminal_id: TERMINAL,
        },
        None,
        0.0,
    );
    saver.save(true).await?;
    assert_eq!(
        ComposerLedger::load(&saver.path)?.read(TERMINAL),
        ComposerRead::Blocked(BlockReason::Untracked)
    );
    Ok(())
}

#[tokio::test]
async fn composer_guard_old_epoch_does_not_reappear_on_disk() -> Result<()> {
    let (_home, saver) = guard_without_event(true).await?;
    saver.ledger.lock().await.resume_host(HostResume {
        epoch: "successor-epoch",
        seq: 1,
        since: None,
        gap: true,
        composer_floor: None,
        composer_gap: None,
    });
    saver.save(true).await?;
    let recovered = ComposerLedger::load(&saver.path)?;
    assert_eq!(recovered.host_cursor(), Some(("successor-epoch", 1)));
    assert_eq!(
        recovered.read(TERMINAL),
        ComposerRead::Blocked(BlockReason::Untracked)
    );
    Ok(())
}

#[tokio::test]
async fn composer_guard_later_release_clears_old_uncertainty() -> Result<()> {
    let (_home, saver) = guard_without_event(false).await?;
    saver.ledger.lock().await.release(TERMINAL);
    saver.save(true).await?;
    assert_eq!(
        ComposerLedger::load(&saver.path)?.read(TERMINAL),
        ComposerRead::Empty
    );
    Ok(())
}

#[tokio::test]
async fn composer_guard_release_preserves_an_in_flight_write() -> Result<()> {
    let (_home, saver) = guard_without_event(false).await?;
    let guard = saver
        .guard(
            vec![(TERMINAL.into(), EPOCH.into(), 1)],
            Instant::now() + BOUND,
        )
        .await?;
    guard.start(TERMINAL, Some("in-flight-writer"), 1);
    saver.ledger.lock().await.release(TERMINAL);
    saver.save(true).await?;
    assert_eq!(ComposerLedger::load(&saver.path)?.read(TERMINAL), GAP);

    guard.settle(TERMINAL);
    saver.save(true).await?;
    assert_eq!(
        ComposerLedger::load(&saver.path)?.read(TERMINAL),
        ComposerRead::Empty
    );
    Ok(())
}

#[tokio::test]
async fn composer_guard_later_submit_clears_an_ack_without_an_event() -> Result<()> {
    let (_home, saver) = guard_without_event(true).await?;
    {
        let mut ledger = saver.ledger.lock().await;
        ledger.observe_host_event(
            EPOCH,
            1,
            HostEvent::Input {
                terminal_id: TERMINAL,
                effect: InputEffect::Cursor,
                interrupt: false,
                submit: Some(true),
                edits: EditSummary::Known(&[Edit::Submit]),
            },
            None,
            0.0,
        );
        ledger.record_submit(TERMINAL, false);
        assert_eq!(ledger.read(TERMINAL), ComposerRead::Empty);
    }
    saver.save(true).await?;
    assert_eq!(
        ComposerLedger::load(&saver.path)?.read(TERMINAL),
        ComposerRead::Empty
    );
    Ok(())
}
