use std::{marker::PhantomData, time::Duration};

use gobby_ingress::sessions::seat_search::Seat;

// A behavior-free surface for the reader ownership tests.
#[derive(Default)]
struct WorkerReaders<Reader>(PhantomData<Reader>);

impl<Reader> WorkerReaders<Reader> {
    async fn reader(
        &mut self,
        _worker: Seat,
        _retry_delay: Duration,
        _connected: impl FnOnce(&Reader) -> bool,
        _attach: impl AsyncFnOnce() -> anyhow::Result<Option<Reader>>,
    ) -> anyhow::Result<Option<&Reader>> {
        Ok(None)
    }

    fn retain(&mut self, _workers: &[Seat]) {}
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
