use std::{collections::HashMap, time::Duration};

use gobby_ingress::sessions::seat_search::Seat;
use tokio::time::Instant;

type WorkerIdentity = (u32, u64);

fn identity(worker: Seat) -> WorkerIdentity {
    (worker.pid, worker.create_time.to_bits())
}

enum ReaderState<Reader> {
    Connected(Reader),
    RetryAt(Instant),
}

pub(super) struct WorkerReaders<Reader> {
    workers: HashMap<WorkerIdentity, ReaderState<Reader>>,
}

impl<Reader> Default for WorkerReaders<Reader> {
    fn default() -> Self {
        Self {
            workers: HashMap::new(),
        }
    }
}

impl<Reader> WorkerReaders<Reader> {
    pub(super) async fn reader(
        &mut self,
        worker: Seat,
        retry_delay: Duration,
        connected: impl FnOnce(&Reader) -> bool,
        attach: impl AsyncFnOnce() -> anyhow::Result<Option<Reader>>,
    ) -> anyhow::Result<Option<&Reader>> {
        if worker.pid == 0 || !worker.create_time.is_finite() || worker.create_time <= 0.0 {
            return Ok(None);
        }
        let now = Instant::now();
        let state = self
            .workers
            .entry(identity(worker))
            .or_insert(ReaderState::RetryAt(now));
        match state {
            ReaderState::Connected(reader) => {
                if !connected(reader) {
                    *state = ReaderState::RetryAt(now + retry_delay);
                }
            }
            ReaderState::RetryAt(retry_at) if now >= *retry_at => {
                // Preserve pacing if the caller cancels an outstanding attach.
                *retry_at = now + retry_delay;
                let result = attach().await;
                *state = ReaderState::RetryAt(Instant::now() + retry_delay);
                if let Some(reader) = result? {
                    *state = ReaderState::Connected(reader);
                }
            }
            ReaderState::RetryAt(_) => {}
        }
        match state {
            ReaderState::Connected(reader) => Ok(Some(reader)),
            ReaderState::RetryAt(_) => Ok(None),
        }
    }

    /// Keep only `workers`, and hand back the readers of the others to stop.
    pub(super) fn retain(&mut self, workers: &[Seat]) -> Vec<Reader> {
        self.workers
            .extract_if(|key, _| !workers.iter().any(|worker| identity(*worker) == *key))
            .filter_map(|(_, state)| match state {
                ReaderState::Connected(reader) => Some(reader),
                ReaderState::RetryAt(_) => None,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const RETRY_DELAY: Duration = Duration::from_secs(2);
    const WORKER: Seat = Seat {
        pid: 103,
        create_time: 10.0,
    };

    #[tokio::test]
    async fn sibling_seats_reuse_one_reader_until_the_worker_is_retired() -> anyhow::Result<()> {
        let mut readers = WorkerReaders::default();
        let attaches = Cell::new(0);
        let attach = async || {
            let generation = attaches.get() + 1;
            attaches.set(generation);
            Ok(Some(generation))
        };

        let first = readers
            .reader(WORKER, RETRY_DELAY, |_| true, attach)
            .await?
            .copied();
        assert_eq!(first, Some(1), "the first exact worker opens a reader");
        readers.retain(&[WORKER]);
        let sibling = readers
            .reader(WORKER, RETRY_DELAY, |_| true, attach)
            .await?
            .copied();
        assert_eq!(sibling, first);
        assert_eq!(attaches.get(), 1, "a sibling must reuse the reader");

        let replacement = Seat {
            create_time: 20.0,
            ..WORKER
        };
        readers.retain(&[replacement]);
        assert_eq!(
            readers
                .reader(replacement, RETRY_DELAY, |_| true, attach)
                .await?
                .copied(),
            Some(2),
            "PID reuse needs a different reader"
        );
        assert_eq!(
            readers
                .reader(WORKER, RETRY_DELAY, |_| true, attach)
                .await?
                .copied(),
            Some(3),
            "an admitted worker returning after retirement gets a fresh reader"
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn failed_attachment_waits_before_retrying_the_same_worker() -> anyhow::Result<()> {
        let mut readers = WorkerReaders::default();
        let attempts = Cell::new(0);
        let attach = async || {
            let attempt = attempts.get() + 1;
            attempts.set(attempt);
            Ok((attempt > 1).then_some(attempt))
        };

        assert!(
            readers
                .reader(WORKER, RETRY_DELAY, |_| true, attach)
                .await?
                .is_none()
        );
        assert_eq!(attempts.get(), 1, "the first attachment is attempted");
        assert!(
            readers
                .reader(WORKER, RETRY_DELAY, |_| true, attach)
                .await?
                .is_none()
        );
        assert_eq!(attempts.get(), 1, "a sibling cannot bypass the retry delay");

        tokio::time::advance(RETRY_DELAY).await;
        assert_eq!(
            readers
                .reader(WORKER, RETRY_DELAY, |_| true, attach)
                .await?
                .copied(),
            Some(2)
        );
        assert_eq!(attempts.get(), 2);
        Ok(())
    }
}
