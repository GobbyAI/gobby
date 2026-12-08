use super::{PREFIX_READ_WORKERS, PrefixReads, lock_admission};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const SHORT: Duration = Duration::from_millis(50);

/// Wait until every worker has released, bounded so a leak fails instead of hanging.
fn settled(reads: &PrefixReads) -> (usize, usize) {
    let bound = Instant::now() + Duration::from_secs(5);
    loop {
        let admission = lock_admission(&reads.state.0);
        if admission.running == 0 || Instant::now() >= bound {
            return (admission.running, admission.parked);
        }
        drop(admission);
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_worker_freed_after_the_deadline_never_starts_the_waiting_read() {
    let reads = PrefixReads::default();
    let started = Arc::new(AtomicBool::new(false));
    let worker_started = Arc::clone(&started);
    let result = thread::scope(|scope| {
        let mut admission = lock_admission(&reads.state.0);
        admission.running = PREFIX_READ_WORKERS;
        let waiter = scope.spawn(|| {
            reads.read_with(SHORT, move || {
                worker_started.store(true, Ordering::SeqCst);
                Some((PathBuf::from("/late"), b"late".to_vec()))
            })
        });
        // Hold the lock past the waiter's deadline, then free both workers at once.
        thread::sleep(SHORT * 3);
        admission.running = 0;
        reads.state.1.notify_all();
        drop(admission);
        waiter.join()
    });
    assert!(matches!(result, Ok(None)));
    assert!(!started.load(Ordering::SeqCst));
    assert_eq!(settled(&reads), (0, 0));
}

#[test]
fn a_read_that_succeeds_after_its_deadline_is_discarded_without_parking() {
    let reads = PrefixReads::default();
    let (started_tx, started_rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let result = thread::scope(|scope| {
        let caller = scope.spawn(|| {
            reads.read_with(SHORT, move || {
                let _ = started_tx.send(());
                let _ = go_rx.recv();
                Some((PathBuf::from("/late"), b"late".to_vec()))
            })
        });
        let _ = started_rx.recv();
        // The worker's result lands while the timed-out caller waits on the held lock.
        let admission = lock_admission(&reads.state.0);
        thread::sleep(SHORT * 3);
        let _ = go_tx.send(());
        thread::sleep(SHORT);
        drop(admission);
        caller.join()
    });
    assert!(matches!(result, Ok(None)));
    assert_eq!(settled(&reads), (0, 0));
}

#[test]
fn a_read_that_panics_after_its_deadline_leaves_no_parked_worker() {
    let reads = PrefixReads::default();
    let (started_tx, started_rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let result = thread::scope(|scope| {
        let caller = scope.spawn(|| {
            reads.read_with(SHORT, move || {
                let _ = started_tx.send(());
                let _ = go_rx.recv();
                panic!("prefix read failed");
            })
        });
        let _ = started_rx.recv();
        // With the lock held the timed-out caller and the finished worker both queue on
        // it, so either may take it first.
        let admission = lock_admission(&reads.state.0);
        thread::sleep(SHORT * 3);
        let _ = go_tx.send(());
        thread::sleep(SHORT);
        drop(admission);
        caller.join()
    });
    assert!(matches!(result, Ok(None)));
    assert_eq!(settled(&reads), (0, 0));
    let next = reads.read_with(SHORT * 20, || {
        Some((PathBuf::from("/next"), b"ok".to_vec()))
    });
    assert_eq!(next, Some((PathBuf::from("/next"), b"ok".to_vec())));
}
