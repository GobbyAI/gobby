//! The `test-support` prefix reader, driven from an integration test as downstream
//! callers use it.

use gobby_core::hook_ledger::EpochScope;
use gobby_workflows::seams::memory::ScriptedCheckout;
use gobby_workflows::seams::{CheckoutReads, LocalCheckout};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const CWD: &str = "/hub/project";

#[test]
fn injected_prefix_reads_keep_admission_deadline_and_limit() {
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let reader_seen = Arc::clone(&seen);
    let local = LocalCheckout::with_prefix_reader(
        Duration::from_millis(50),
        move |word: &str, base: Option<&Path>, limit: usize| {
            if let Ok(mut seen) = reader_seen.lock() {
                seen.push((word.to_owned(), base.map(Path::to_path_buf), limit));
            }
            let _ = entered_tx.send(());
            if word == "slow.sh" {
                if let Ok(release) = release_rx.lock() {
                    let _ = release.recv();
                }
                return None;
            }
            Some((
                PathBuf::from("/hub/project").join(word),
                b"#!/bin/sh".to_vec(),
            ))
        },
    );
    let mut backend = ScriptedCheckout::default();
    let mut reads = CheckoutReads::new(EpochScope::Local, CWD, &local, &mut backend);
    let base = Path::new("/hub/project");

    // Two reads still running at their deadline park both workers, so a third is refused
    // without reaching the reader.
    assert_eq!(reads.read_prefix("slow.sh", Some(base), 4), Ok(None));
    assert_eq!(reads.read_prefix("slow.sh", Some(base), 4), Ok(None));
    // Count only once both workers have entered the reader, however late they were scheduled.
    for _ in 0..2 {
        assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
    }
    assert_eq!(reads.read_prefix("run.sh", Some(base), 8), Ok(None));
    assert_eq!(entered_rx.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert_eq!(seen.lock().map(|seen| seen.len()).ok(), Some(2));

    // Released, the parked workers free their slots and the next read is served with the
    // caller's base and limit.
    let _ = release_tx.send(());
    let _ = release_tx.send(());
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let served = loop {
        let read = reads.read_prefix("run.sh", Some(base), 8);
        if read != Ok(None) || std::time::Instant::now() >= deadline {
            break read;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(
        served,
        Ok(Some((
            PathBuf::from("/hub/project/run.sh"),
            b"#!/bin/sh".to_vec()
        )))
    );
    let last = seen.lock().ok().and_then(|seen| seen.last().cloned());
    assert_eq!(
        last,
        Some(("run.sh".to_owned(), Some(PathBuf::from("/hub/project")), 8))
    );
}
