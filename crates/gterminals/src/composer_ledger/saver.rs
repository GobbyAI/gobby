//! Save ownership for one native terminal generation.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as SyncMutex, MutexGuard};
use std::time::Duration;

use gobby_core::durable_file::try_exclusive_lock;
use tokio::sync::Mutex;
use tokio::time::{self, Instant};

use super::persistence::{Snapshot, write_snapshot};
use super::{ComposerLedger, WriteGuard};

const LOG_TARGET: &str = "gobby.terminals.composer";

#[cfg(test)]
mod tests;

/// A generation's exclusive save lane, shared by the feed and control writes.
pub struct ComposerSaver {
    owner: SyncMutex<Owner>,
    delivery: Arc<AtomicBool>,
    lane: Arc<Mutex<Option<Snapshot>>>,
    ledger: Arc<Mutex<ComposerLedger>>,
    path: PathBuf,
    #[cfg(test)]
    before_publish: SyncMutex<Option<tests::PublicationBarrier>>,
}

enum Owner {
    Pending,
    Open(Arc<File>),
    Closed,
}

impl ComposerSaver {
    fn new(home: &Path, ledger: Arc<Mutex<ComposerLedger>>) -> Arc<Self> {
        Arc::new(Self {
            owner: SyncMutex::new(Owner::Pending),
            delivery: Arc::new(AtomicBool::new(false)),
            lane: Arc::new(Mutex::new(None)),
            ledger,
            path: home.join("runtime/composer_ledger.json"),
            #[cfg(test)]
            before_publish: SyncMutex::new(None),
        })
    }

    /// Try exclusive save ownership before reading the predecessor's snapshot.
    pub async fn acquire(home: &Path, ledger: Arc<Mutex<ComposerLedger>>) -> io::Result<Arc<Self>> {
        let saver = Self::new(home, ledger);
        saver.try_acquire().await?;
        Ok(saver)
    }

    /// Fence delivery until this generation has acquired and replayed its checkpoint.
    pub async fn pending(home: &Path, ledger: Arc<Mutex<ComposerLedger>>) -> Arc<Self> {
        let saver = Self::new(home, ledger);
        {
            let mut ledger = saver.ledger.lock().await;
            ledger.delivery_owner = Some(Arc::clone(&saver.delivery));
            ledger.await_subscription();
        }
        saver
    }

    /// Try the file lock once. A failed attempt leaves the pending saver fenced.
    pub async fn try_acquire(&self) -> io::Result<()> {
        let lane = Arc::clone(&self.lane).lock_owned().await;
        match &*self.owner() {
            Owner::Open(_) => return Ok(()),
            Owner::Closed => return Err(io::ErrorKind::BrokenPipe.into()),
            Owner::Pending => {}
        }
        let path = self.path.clone();
        // Cancellation drops the waiter. The blocking attempt still owns the lane.
        let acquired = tokio::task::spawn_blocking(move || {
            let directory = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
            fs::create_dir_all(directory)?;
            let mut options = OpenOptions::new();
            options.write(true).create(true).truncate(false);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let owner = options.open(directory.join("composer_ledger.lock"))?;
            if !try_exclusive_lock(&owner)? {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let loaded = ComposerLedger::load(&path).unwrap_or_else(|error| {
                tracing::warn!(target: LOG_TARGET, kind = ?error.kind(), "Composer snapshot could not be recovered");
                ComposerLedger::unreadable()
            });
            Ok::<_, io::Error>((owner, loaded, lane))
        })
        .await
        .map_err(io::Error::other)??;
        let mut ledger = self.ledger.lock().await;
        let (owner, mut loaded, _lane) = acquired;
        let mut phase = self.owner();
        if !matches!(*phase, Owner::Pending) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        loaded.delivery_owner = Some(Arc::clone(&self.delivery));
        loaded.await_subscription();
        *ledger = loaded;
        *phase = Owner::Open(Arc::new(owner));
        self.delivery.store(true, Ordering::Release);
        Ok(())
    }

    /// Drive saves inside the generation's task so shutdown can cancel the waiter.
    pub async fn run_periodic(&self, interval: Duration) {
        loop {
            time::sleep(interval).await;
            if !self.is_open() {
                return;
            }
            if let Err(error) = self.save(false).await
                && error.kind() != io::ErrorKind::InvalidData
            {
                tracing::warn!(target: LOG_TARGET, kind = ?error.kind(), "Composer snapshot save failed");
            }
        }
    }

    /// Close admission and delivery proof synchronously, including for an existing reader.
    pub fn close(&self) {
        let mut owner = self.owner();
        self.delivery.store(false, Ordering::Release);
        *owner = Owner::Closed;
    }

    /// Wait for a publication already inside the lane to finish.
    pub async fn drained(&self) {
        drop(self.lane.lock().await);
    }

    pub(crate) fn is_open(&self) -> bool {
        self.delivery.load(Ordering::Acquire)
    }

    pub(crate) async fn guard(
        &self,
        targets: Vec<(String, String, usize)>,
        deadline: Instant,
    ) -> io::Result<WriteGuard> {
        if !self.is_open() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let terminal_ids: Vec<_> = targets.iter().map(|(id, _, _)| id.clone()).collect();
        let result: io::Result<WriteGuard> = match time::timeout_at(deadline, async {
            let guard = self.ledger.lock().await.guards.begin(targets);
            self.save(true).await?;
            Ok(guard)
        })
        .await
        {
            Ok(result) => result,
            Err(_) => Err(io::ErrorKind::TimedOut.into()),
        };
        if let Err(error) = &result {
            tracing::warn!(target: LOG_TARGET, terminal_ids = ?terminal_ids, kind = ?error.kind(), "Composer guard save failed");
        }
        result
    }

    fn owner(&self) -> MutexGuard<'_, Owner> {
        self.owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn save(&self, required: bool) -> io::Result<()> {
        let mut lane = Arc::clone(&self.lane).lock_owned().await;
        let owner = match &*self.owner() {
            Owner::Open(owner) => Arc::clone(owner),
            Owner::Pending | Owner::Closed => return Err(io::ErrorKind::BrokenPipe.into()),
        };
        let snapshot = {
            let ledger = self.ledger.lock().await;
            if ledger.unreadable_snapshot {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Snapshot::capture(&ledger)
        };
        if !required && lane.as_ref() == Some(&snapshot) {
            return Ok(());
        }
        let path = self.path.clone();
        #[cfg(test)]
        let before_publish = self.before_publish.lock().unwrap().take();
        tokio::task::spawn_blocking(move || {
            let _owner = owner;
            #[cfg(test)]
            if let Some(barrier) = before_publish {
                barrier.wait()?;
            }
            write_snapshot(&snapshot, &path)?;
            *lane = Some(snapshot);
            Ok(())
        })
        .await
        .map_err(io::Error::other)?
    }
}

impl Drop for ComposerSaver {
    fn drop(&mut self) {
        self.close();
    }
}
