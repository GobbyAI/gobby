use gobby_core::pid_file::{decode_record, encode_record};

// Canonical daemon claim from the shared Python/Rust PID record fixtures.
const DAEMON_RECORD: &str = concat!(
    r#"{"ack":null,"boot_id":"golden:boot","checksum":"#,
    r#""0b2aaf512f96dcb64b8863b40e7024e12dadec97e42fa5a80622490a6dbbcf74","generation":7,"#,
    r#""pid":4242,"reservation":null,"role":"daemon","state":"daemon","version":1}"#,
);

#[test]
fn record_bytes_are_unchanged() -> anyhow::Result<()> {
    let bytes = DAEMON_RECORD.as_bytes();
    let record = decode_record(bytes).expect("read the existing daemon record");
    assert_eq!(encode_record(&record)?, bytes);
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_live_reservation_refuses_a_second_start() -> anyhow::Result<()> {
    use gobby_core::pid_file::{
        ProbeState, cancel_service_reservation, probe_daemon_lock, reserve_service_start,
    };

    let dir = tempfile::tempdir()?;
    let pid_file = dir.path().join("gobby.pid");
    let first = reserve_service_start(&pid_file, "systemd")?;
    assert_eq!(probe_daemon_lock(&pid_file)?, ProbeState::LiveReservation);
    assert!(matches!(
        reserve_service_start(&pid_file, "systemd"),
        Err(error) if error.to_string() == "a service start reservation is already live"
    ));
    assert_eq!(cancel_service_reservation(&pid_file)?, ProbeState::Absent);
    assert!(!first.nonce_path.exists());

    let second = reserve_service_start(&pid_file, "systemd")?;
    assert!(second.nonce_path.exists());
    assert_eq!(probe_daemon_lock(&pid_file)?, ProbeState::LiveReservation);
    Ok(())
}

#[cfg(unix)]
#[test]
fn matched_cancellation_clears_the_issued_reservation() -> anyhow::Result<()> {
    use gobby_core::pid_file::{
        ProbeState, cancel_issued_service_reservation, probe_daemon_lock, reserve_service_start,
    };

    let dir = tempfile::tempdir()?;
    let pid_file = dir.path().join("gobby.pid");
    let issued = reserve_service_start(&pid_file, "systemd")?;

    assert!(cancel_issued_service_reservation(&pid_file, &issued)?);
    assert_eq!(probe_daemon_lock(&pid_file)?, ProbeState::Absent);
    assert!(!issued.nonce_path.exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_late_cancel_keeps_a_newer_reservation() -> anyhow::Result<()> {
    use gobby_core::pid_file::{
        ProbeState, cancel_issued_service_reservation, cancel_service_reservation,
        probe_daemon_lock, reserve_service_start,
    };

    let dir = tempfile::tempdir()?;
    let pid_file = dir.path().join("gobby.pid");
    let old = reserve_service_start(&pid_file, "systemd")?;
    cancel_service_reservation(&pid_file)?;
    let current = reserve_service_start(&pid_file, "systemd")?;
    let lock = dir.path().join("gobby.pid.lock");
    let lock_bytes = std::fs::read(&lock)?;
    let nonce_bytes = std::fs::read(&current.nonce_path)?;
    assert_eq!(old.nonce_path, current.nonce_path);

    assert!(!cancel_issued_service_reservation(&pid_file, &old)?);
    let mut wrong_path = current.clone();
    wrong_path.nonce_path = dir.path().join("another-nonce-file");
    assert!(!cancel_issued_service_reservation(&pid_file, &wrong_path)?);
    assert_eq!(probe_daemon_lock(&pid_file)?, ProbeState::LiveReservation);
    assert!(std::fs::read(&lock)? == lock_bytes, "lock record changed");
    assert!(
        std::fs::read(&current.nonce_path)? == nonce_bytes,
        "nonce changed"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn matched_cancellation_tolerates_a_missing_reservation() -> anyhow::Result<()> {
    use gobby_core::pid_file::{
        cancel_issued_service_reservation, cancel_service_reservation, reserve_service_start,
    };

    let dir = tempfile::tempdir()?;
    let pid_file = dir.path().join("gobby.pid");
    let issued = reserve_service_start(&pid_file, "systemd")?;
    cancel_service_reservation(&pid_file)?;
    assert!(!cancel_issued_service_reservation(&pid_file, &issued)?);

    let lock = dir.path().join("gobby.pid.lock");
    std::fs::remove_file(&lock)?;
    assert!(!cancel_issued_service_reservation(&pid_file, &issued)?);
    assert!(!lock.exists());
    assert!(!issued.nonce_path.exists());
    Ok(())
}
