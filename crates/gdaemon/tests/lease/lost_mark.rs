//! An involuntary loss marks the lease's write fence before any watcher can see `Lost`; a
//! deliberate end leaves the fence as it is.

use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context as TaskContext, Wake, Waker};

use gobby_core::write_fence::WriteFence;
use gobby_daemon::lease::FencedError;
use tokio::sync::watch;

use super::*;

/// Records, inside the wake that announces `Lost`, whether the fence was already marked.
struct AtLoss {
    fence: WriteFence,
    state: watch::Receiver<LeaseState>,
    marked: Mutex<Option<bool>>,
}

impl Wake for AtLoss {
    fn wake(self: Arc<Self>) {
        if *self.state.borrow() == LeaseState::Lost {
            *self.marked.lock().expect("the record") = Some(self.fence.is_lost());
        }
    }
}

/// A watcher parked on the lease's next state change.
pub(crate) struct Parked {
    record: Arc<AtLoss>,
    _change: Pin<Box<dyn Future<Output = bool>>>,
}

impl Parked {
    pub(crate) fn on(lease: &ActiveDaemonLease) -> Result<Self> {
        let record = Arc::new(AtLoss {
            fence: lease.write_fence().context("the lease has no fence")?,
            state: lease.subscribe(),
            marked: Mutex::new(None),
        });
        let mut state = lease.subscribe();
        let mut change: Pin<Box<dyn Future<Output = bool>>> =
            Box::pin(async move { state.changed().await.is_ok() });
        let waker = Waker::from(Arc::clone(&record));
        ensure!(
            change
                .as_mut()
                .poll(&mut TaskContext::from_waker(&waker))
                .is_pending(),
            "the lease changed before the test began"
        );
        Ok(Self {
            record,
            _change: change,
        })
    }

    /// `None` until `Lost` is published, then whether the mark was already set.
    pub(crate) fn marked(&self) -> Option<bool> {
        *self.record.marked.lock().expect("the record")
    }
}

pub(crate) const MARKED_FIRST: Option<bool> = Some(true);

#[tokio::test]
async fn a_failed_heartbeat_marks_the_fence_before_lost_is_seen() -> Result<()> {
    database_case(async |db| {
        let token = Uuid::new_v4().to_string();
        let mut lease = db.lease(&token)?;
        let probe = db.lease(&token)?;
        ensure!(lease.try_acquire().await?, "fixture must hold the lease");
        let handed_out = lease.write_fence().context("the lease has no fence")?;
        let parked = Parked::on(&lease)?;
        let pid = probe.owner().await?.context("the lease has no owner")?.pid;
        terminate_session(db, pid).await?;

        assert!(lease.heartbeat().await.is_err());

        assert_eq!(parked.marked(), MARKED_FIRST);
        assert!(handed_out.is_lost(), "every fence of this lease is marked");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_dropped_heartbeat_marks_the_fence_before_lost_is_seen() -> Result<()> {
    database_case(async |db| {
        let mut lease = db.lease(&Uuid::new_v4().to_string())?;
        ensure!(lease.try_acquire().await?, "fixture must hold the lease");
        let parked = Parked::on(&lease)?;

        let mut beat = Box::pin(lease.heartbeat());
        assert!(futures_util::poll!(beat.as_mut()).is_pending());
        drop(beat);

        assert_eq!(parked.marked(), MARKED_FIRST);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_fenced_transaction_whose_session_dies_marks_the_fence_before_lost_is_seen() -> Result<()>
{
    database_case(async |db| {
        let mut lease = db.lease(&Uuid::new_v4().to_string())?;
        ensure!(lease.try_acquire().await?, "fixture must hold the lease");
        let parked = Parked::on(&lease)?;

        let bound = Duration::from_secs(5);
        let outcome: Result<(), FencedError<tokio_postgres::Error>> = lease
            .run_fenced(bound, bound, |transaction, _| {
                async move {
                    transaction
                        .execute("SELECT pg_terminate_backend(pg_backend_pid())", &[])
                        .await
                        .map(drop)
                }
                .boxed()
            })
            .await;

        assert!(matches!(outcome, Err(FencedError::Lost(_))), "{outcome:?}");
        assert_eq!(parked.marked(), MARKED_FIRST);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn deliberate_ends_leave_the_fence_unmarked() -> Result<()> {
    database_case(async |db| {
        let mut released = db.lease(&Uuid::new_v4().to_string())?;
        ensure!(released.try_acquire().await?, "fixture must hold the lease");
        let of_released = released.write_fence().context("the lease has no fence")?;
        released.release().await?;

        let mut ended = db.lease(&Uuid::new_v4().to_string())?;
        ensure!(ended.try_acquire().await?, "fixture must hold the lease");
        let of_ended = ended.write_fence().context("the lease has no fence")?;
        ended.loss().publish();
        assert_eq!(*ended.subscribe().borrow(), LeaseState::Lost);
        let after_publish = of_ended.is_lost();
        drop(ended);

        assert!(!of_released.is_lost(), "a release is not a loss");
        assert!(!after_publish, "a published end is not a loss");
        assert!(!of_ended.is_lost(), "a drop is not a loss");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_reacquired_lease_has_an_unmarked_fence() -> Result<()> {
    database_case(async |db| {
        let token = Uuid::new_v4().to_string();
        let mut lease = db.lease(&token)?;
        let probe = db.lease(&token)?;
        ensure!(lease.try_acquire().await?, "fixture must hold the lease");
        let lost = lease.write_fence().context("the lease has no fence")?;
        let pid = probe.owner().await?.context("the lease has no owner")?.pid;
        terminate_session(db, pid).await?;
        assert!(lease.heartbeat().await.is_err());
        wait_until_unowned(&probe).await?;

        ensure!(lease.try_acquire().await?, "the lease must be reacquired");
        let fresh = lease.write_fence().context("the lease has no fence")?;

        assert!(lost.is_lost(), "the old fence stays marked");
        assert!(!fresh.is_lost(), "the new lease starts unmarked");
        lease.release().await
    })
    .await
}
