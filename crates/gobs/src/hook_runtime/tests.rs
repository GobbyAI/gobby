use std::sync::mpsc;

use super::*;

#[test]
fn slow_read_expires_the_snapshot_and_holds_its_only_slot() {
    let (started, reads) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    let mut first = true;
    let observer = Observer::start_reader(Path::new("fixture-home"), move |home| {
        // Dropping the test ends a blocked read even if an assertion fails.
        let _ = started.send(());
        if !first {
            let _ = blocked.recv();
        }
        first = false;
        let mut stamp = unreadable(stamp_path(home), ErrorKind::Other);
        stamp.state = State::Compatible;
        stamp
    })
    .expect("stamp observer starts");

    let startup_timeout = Duration::from_secs(5);
    reads.recv_timeout(startup_timeout).expect("initial read");
    let deadline = Instant::now() + startup_timeout;
    while observer.snapshot().state != State::Compatible {
        assert!(
            Instant::now() < deadline,
            "initial observation was never published"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    reads.recv_timeout(startup_timeout).expect("second read");
    let retry_window = REFRESH_INTERVAL + READ_DEADLINE + Duration::from_millis(50);
    assert_eq!(
        reads.recv_timeout(retry_window),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    let degraded = observer.snapshot();
    assert!(degraded.is_degraded());
    assert_eq!(
        degraded.detail,
        "Runtime stamp could not be read (OSError)."
    );

    drop(observer);
    release.send(()).expect("stalled read still owns the slot");
}
