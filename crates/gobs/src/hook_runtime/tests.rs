use std::sync::mpsc;

use super::*;

#[test]
fn idle_freshness_survives_scheduling_delay_but_late_results_are_discarded() {
    let at = Instant::now();
    let stamp = unreadable(stamp_path(Path::new("fixture-home")), ErrorKind::Other);
    let mut observation =
        Observation::completed(stamp.clone(), at, at + READ_DEADLINE).expect("timely result");
    let delayed_start = at + REFRESH_INTERVAL + Duration::from_secs(1);
    assert!(observation.is_fresh_at(delayed_start));

    let deadline = delayed_start + READ_DEADLINE;
    observation.limit_to_read_deadline(deadline);
    assert!(observation.is_fresh_at(delayed_start));
    assert!(!observation.is_fresh_at(deadline));

    let late = deadline + Duration::from_millis(1);
    observation.limit_to_read_deadline(late + READ_DEADLINE);
    assert!(!observation.is_fresh_at(late));
    assert!(Observation::completed(stamp, late, deadline).is_none());
}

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
    reads.recv_timeout(startup_timeout).expect("second read");
    // Starting the second read proves the first has already been published.
    // Inspect the stored sample before checking what callers see after expiry.
    assert_eq!(
        observer
            .observation
            .lock()
            .expect("observation lock")
            .as_ref()
            .map(|sample| sample.stamp.state),
        Some(State::Compatible)
    );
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

#[cfg(windows)]
#[test]
fn opened_stamp_handle_refuses_a_reparse_point() -> io::Result<()> {
    use std::os::windows::fs::symlink_file;

    const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;
    let home = tempfile::tempdir()?;
    let real = home.path().join("real.json");
    let link = home.path().join("stamp.json");
    fs::write(&real, b"{}")?;
    assert_eq!(read_regular_stamp(&real)?.as_slice(), b"{}");
    match symlink_file(&real, &link) {
        Ok(()) => {}
        Err(error) if error.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD) => {
            eprintln!(
                "Windows fixture cannot create file symlinks without developer mode or privilege"
            );
            return Ok(());
        }
        Err(error) => return Err(error),
    }

    // Call the open step directly to model replacement after the path check.
    let error = open_regular_stamp(&link).expect_err("opened reparse point must be refused");
    assert_eq!(error.kind(), ErrorKind::InvalidData);
    Ok(())
}
