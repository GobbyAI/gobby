//! Save ownership for one native terminal generation.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as SyncMutex, MutexGuard};
use std::time::Duration;

use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio::time::{self, Instant};

use super::persistence::{Snapshot, write_snapshot};
use super::{ComposerLedger, WriteGuard};

const LOG_TARGET: &str = "gobby.terminals.composer";

#[cfg(test)]
mod tests;

/// A generation's exclusive save lane, shared by the feed and control writes.
pub struct ComposerSaver {
    owner: SyncMutex<Option<Arc<File>>>,
    lane: Arc<Mutex<Option<Snapshot>>>,
    ledger: Arc<Mutex<ComposerLedger>>,
    path: PathBuf,
    #[cfg(test)]
    before_publish: SyncMutex<Option<tests::PublicationBarrier>>,
}

impl ComposerSaver {
    /// Acquire exclusive save ownership before reading the predecessor's snapshot.
    /// An unreadable predecessor leaves the ledger blocked and preserves the file.
    pub async fn acquire(home: &Path, ledger: Arc<Mutex<ComposerLedger>>) -> io::Result<Arc<Self>> {
        let directory = home.join("runtime");
        let (owner, path, loaded) = tokio::task::spawn_blocking(move || {
            fs::create_dir_all(&directory)?;
            let mut options = OpenOptions::new();
            options.write(true).create(true).truncate(false);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let owner = options.open(directory.join("composer_ledger.lock"))?;
            owner.try_lock().map_err(io::Error::from)?;
            let path = directory.join("composer_ledger.json");
            let loaded = ComposerLedger::load(&path).unwrap_or_else(|error| {
                tracing::warn!(target: LOG_TARGET, kind = ?error.kind(), "Composer snapshot could not be recovered");
                ComposerLedger::unreadable()
            });
            Ok::<_, io::Error>((owner, path, loaded))
        })
        .await
        .map_err(io::Error::other)??;
        *ledger.lock().await = loaded;
        Ok(Arc::new(Self {
            owner: SyncMutex::new(Some(Arc::new(owner))),
            lane: Arc::new(Mutex::new(None)),
            ledger,
            path,
            #[cfg(test)]
            before_publish: SyncMutex::new(None),
        }))
    }

    /// Start the leased periodic saver after acquiring the file lock.
    pub fn start_periodic(self: &Arc<Self>, seconds: f64) -> io::Result<JoinHandle<()>> {
        if !seconds.is_finite() || seconds <= 0.0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let saver = Arc::clone(self);
        Ok(tokio::spawn(async move {
            loop {
                wait_interval(seconds).await;
                if saver.owner().is_none() {
                    return;
                }
                if let Err(error) = saver.save(false).await
                    && error.kind() != io::ErrorKind::InvalidData
                {
                    tracing::warn!(target: LOG_TARGET, kind = ?error.kind(), "Composer snapshot save failed");
                }
            }
        }))
    }

    /// Close admission. Any blocking publication retains its own lock reference.
    pub fn close(&self) {
        drop(self.owner().take());
    }

    /// Wait for a publication already inside the lane to finish.
    pub async fn drained(&self) {
        drop(self.lane.lock().await);
    }

    pub(crate) fn is_open(&self) -> bool {
        self.owner().is_some()
    }

    pub(crate) async fn guard(
        &self,
        targets: Vec<(String, String, usize)>,
        deadline: Instant,
    ) -> io::Result<WriteGuard> {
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

    fn owner(&self) -> MutexGuard<'_, Option<Arc<File>>> {
        self.owner.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn save(&self, required: bool) -> io::Result<()> {
        let mut lane = Arc::clone(&self.lane).lock_owned().await;
        let owner = self
            .owner()
            .clone()
            .ok_or(io::ErrorKind::BrokenPipe)?;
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

async fn wait_interval(seconds: f64) {
    // A finite configured interval can be larger than a platform Instant.
    // Recheck elapsed time on intermediate wakes without publishing early.
    const TIMER_SLICE_SECONDS: f64 = 86_400.0;
    let start = Instant::now();
    loop {
        let remaining = seconds - start.elapsed().as_secs_f64();
        if remaining <= 0.0 {
            return;
        }
        time::sleep(Duration::from_secs_f64(remaining.min(TIMER_SLICE_SECONDS))).await;
    }
}
