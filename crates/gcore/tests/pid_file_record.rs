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
fn a_fifo_pid_record_refuses_maintenance_promptly() -> anyhow::Result<()> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;
    use std::process::Command;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use gobby_core::pid_file::{MaintenanceBusy, MaintenanceClaimError, require_maintenance_claim};

    let dir = tempfile::tempdir()?;
    let pid_file = dir.path().join("gobby.pid");
    assert!(Command::new("mkfifo").arg(&pid_file).status()?.success());
    let worker_pid = pid_file.clone();
    let (send, receive) = mpsc::sync_channel(1);
    let worker = thread::spawn(move || send.send(require_maintenance_claim(&worker_pid, None)));

    let outcome = receive.recv_timeout(Duration::from_secs(3));
    if outcome.is_err() {
        // Opening and closing the writer releases an older reader blocked on the fixture FIFO.
        let _ = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&pid_file);
    }
    let result = outcome.expect("maintenance claim timed out on a FIFO PID record");
    assert!(worker.join().expect("claim worker").is_ok());
    assert!(matches!(
        result,
        Err(MaintenanceClaimError::Busy(MaintenanceBusy::Unverified))
    ));
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_symlink_to_a_live_pid_refuses_maintenance() -> anyhow::Result<()> {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::process::{Command, Stdio};

    use gobby_core::pid_file::{MaintenanceBusy, MaintenanceClaimError, require_maintenance_claim};

    let dir = tempfile::tempdir()?;
    let pid_file = dir.path().join("gobby.pid");
    let target = dir.path().join("other.pid");
    let mut child = Command::new("/bin/cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    let outcome = (|| {
        fs::write(&target, format!("{}\n", child.id()))?;
        symlink(&target, &pid_file)?;
        Ok::<_, std::io::Error>(require_maintenance_claim(&pid_file, None))
    })();
    assert!(child.wait()?.success());
    assert!(matches!(
        outcome?,
        Err(MaintenanceClaimError::Busy(MaintenanceBusy::Unverified))
    ));
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_malformed_regular_pid_is_absent_for_maintenance() -> anyhow::Result<()> {
    use std::fs;

    use gobby_core::pid_file::{MaintenanceAdmission, require_maintenance_claim};

    let dir = tempfile::tempdir()?;
    let pid_file = dir.path().join("gobby.pid");
    fs::write(&pid_file, b"malformed")?;
    let admission = require_maintenance_claim(&pid_file, None);
    assert!(matches!(admission, Ok(MaintenanceAdmission::Acquired(_))));
    assert_eq!(fs::read(pid_file)?, b"malformed");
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
fn a_converted_service_claim_acknowledges_its_issued_nonce() -> anyhow::Result<()> {
    use gobby_core::pid_file::{
        convert_or_acquire_service_claim, decode_record, reserve_service_start,
    };

    let dir = tempfile::tempdir()?;
    let pid_file = dir.path().join("gobby.pid");
    let reservation = reserve_service_start(&pid_file, "systemd")?;
    let claim = convert_or_acquire_service_claim(&pid_file, Some(&reservation.nonce_path))?;
    let bytes = std::fs::read(pid_file.with_extension("pid.lock"))?;
    let record = decode_record(&bytes).expect("converted claim has a readable record");
    let ack: serde_json::Value = serde_json::from_str(record["ack"].get())?;

    assert_eq!(ack["status"], "converted");
    assert_eq!(ack["pid"], std::process::id());
    assert!(
        ack["nonce"] == reservation.nonce,
        "the converted claim must name exactly the issued nonce"
    );
    drop(claim);
    Ok(())
}

#[cfg(unix)]
#[test]
fn python_reads_the_new_record() -> anyhow::Result<()> {
    let result = python_reads_the_stop_hold(None)?;
    assert!(
        result.status.success(),
        "Python legacy stop hold: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn python_reads_the_boot_session_field() -> anyhow::Result<()> {
    let result = python_reads_the_stop_hold(Some("456789ab-cdef-4123-8567-89abcdef0123"))?;
    assert!(
        result.status.success(),
        "Python stop hold with kernel boot session: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(())
}

#[cfg(unix)]
fn python_reads_the_stop_hold(
    boot_session_id: Option<&str>,
) -> anyhow::Result<std::process::Output> {
    use gobby_core::pid_file::{
        Role, claim_pid_file, convert_or_acquire_service_claim, decode_record, encode_record,
        reservation_is_live, reserve_service_start,
    };
    use serde_json::json;
    use std::process::Command;

    let dir = tempfile::tempdir()?;
    let pid_file = dir.path().join("gobby.pid");
    let reservation = reserve_service_start(&pid_file, "systemd")?;
    let _claim = convert_or_acquire_service_claim(&pid_file, Some(&reservation.nonce_path))?;
    let hold_file = dir.path().join("hold.pid.lock");
    if let Some(boot_session_id) = boot_session_id {
        let hold_pid = dir.path().join("hold.pid");
        let mut owner = claim_pid_file(&hold_pid, Role::Maintenance)?.expect("maintenance");
        owner.begin_service_stop("systemd", None)?;
        drop(owner);
        let bytes = std::fs::read(&hold_file)?;
        let mut record = decode_record(&bytes).expect("native stop hold must decode");
        let mut hold: serde_json::Value = serde_json::from_str(record["reservation"].get())?;
        hold["boot_session_id"] = json!(boot_session_id);
        record.insert(
            "reservation".into(),
            serde_json::value::to_raw_value(&hold)?,
        );
        std::fs::write(&hold_file, encode_record(&record)?)?;
    } else {
        let hold = json!({
            "backend": "systemd",
            "nonce": "stop-not-settled-local",
            "nonce_path": dir.path().join("no-nonce"),
            "issued_at": 1_800_000_000.0,
            "boot_id": "fixture-boot",
            "age_bound_seconds": i64::MAX,
            "client": {"pid": 42, "birth_time_bits": 1234},
        });
        assert!(reservation_is_live(
            Some(&hold),
            1_800_000_045.0,
            "fixture-boot"
        ));
        assert!(!reservation_is_live(
            Some(&hold),
            1_800_000_045.0,
            "next-boot"
        ));
        std::fs::write(
            &hold_file,
            encode_record(&json!({"state": "transitioning", "role": null, "reservation": hold}))?,
        )?;
    }

    let result = Command::new("uv")
        .args([
            "run",
            "--no-sync",
            "python",
            "-c",
            r#"
import os
import sys
from functools import partial
from pathlib import Path
from unittest.mock import patch
from gobby.cli.daemon_singleton import stop_singleton_gate
from gobby.runner_pid_file import (
    ProbeState, SERVICE_NONCE_ENV, SingletonReservationError, claim_pid_file,
    convert_or_acquire_service_claim, probe_daemon_lock, reserve_service_start,
)
from gobby.runner_pid_record import decode_record, reservation_is_live

pid_file, hold_file = map(Path, sys.argv[1:3])
boot_session_id = sys.argv[3] or None
assert probe_daemon_lock(pid_file).state is ProbeState.DAEMON, 'converted daemon unreadable'
converted = decode_record(pid_file.with_suffix('.pid.lock').read_bytes())
before = hold_file.read_bytes()
record = decode_record(before)
hold = record['reservation']
assert hold.get('boot_session_id') == boot_session_id, 'kernel boot session unreadable'
if boot_session_id is None:
    assert hold['client'] == {'pid': 42, 'birth_time_bits': 1234}, 'stop client identity unreadable'
else:
    assert record['role'] == 'transitioning', 'native hold role unreadable'
    assert hold['stopped'] is None, 'native hold stopped identity unreadable'
now = hold['issued_at'] + 45
boot_id = hold['boot_id']
assert reservation_is_live(hold, now=now, boot_id=boot_id), 'hold expired'
assert not reservation_is_live(hold, now=now, boot_id='next-boot'), 'hold survived reboot'
hold_pid = hold_file.with_suffix('')
with (
    patch('gobby.runner_pid_record.current_time', return_value=now),
    patch('gobby.runner_pid_record.current_boot_id', return_value=boot_id),
    patch.dict(os.environ, {SERVICE_NONCE_ENV: hold['nonce_path']}),
):
    assert claim_pid_file(hold_pid) is None, 'Python direct start passed the hold'
    for start in (convert_or_acquire_service_claim, partial(reserve_service_start, backend='fixture')):
        try:
            start(hold_pid)
        except SingletonReservationError:
            pass
        else:
            raise AssertionError('Python service start passed the hold')
    assert stop_singleton_gate(hold_pid)[0] == 'refuse', 'Python stop cleared the hold'
assert hold_file.read_bytes() == before, 'a Python operation changed the hold'
assert converted['ack'].get('nonce'), 'conversion omitted the optional nonce'
"#,
        ])
        .arg(&pid_file)
        .arg(&hold_file)
        .arg(boot_session_id.unwrap_or_default())
        .output()?;
    Ok(result)
}

#[cfg(unix)]
#[test]
fn a_recorded_stop_client_must_exit_before_recovery() -> anyhow::Result<()> {
    use gobby_core::pid_file::{ServiceStopRecovery, recover_service_stop_hold};
    use gobby_core::process_identity::process_birth_identity;
    use serde_json::json;
    use std::process::{Command, Stdio};

    let dir = tempfile::tempdir()?;
    let pid_file = dir.path().join("gobby.pid");
    let lock = pid_file.with_extension("pid.lock");
    let mut client = Command::new("/bin/sh")
        .args(["-c", "read -r line"])
        .stdin(Stdio::piped())
        .spawn()?;
    let pid = client.id();
    let birth = process_birth_identity(pid)
        .expect("the fake client is alive")
        .created_at
        .to_bits();
    let record_with = |client| {
        encode_record(&json!({
        "state": "transitioning", "role": null, "generation": 7,
        "reservation": {"backend": "systemd", "nonce": "stop-not-settled-local", "stopped": null, "client": client},
        }))
    };
    for recorded_birth in [birth, birth ^ 1] {
        let bytes = record_with(json!({"pid":pid,"birth_time_bits":recorded_birth}))?;
        std::fs::write(&lock, &bytes)?;
        let mut queried = false;
        let outcome = recover_service_stop_hold(&pid_file, |_| {
            queried = true;
            Ok(true)
        })?;
        assert_eq!(outcome, ServiceStopRecovery::Unsettled);
        assert!(!queried, "a live or unverified client can still submit");
        assert_eq!(std::fs::read(&lock)?, bytes);
    }
    drop(client.stdin.take());
    client.wait()?;
    let outcome = recover_service_stop_hold(&pid_file, |backend| Ok(backend == "systemd"))?;
    assert_eq!(outcome, ServiceStopRecovery::Cleared);
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_torn_stop_client_publication_can_never_clear_the_hold() -> anyhow::Result<()> {
    use gobby_core::pid_file::{
        Role, ServiceStopRecovery, claim_pid_file, recover_service_stop_hold,
    };
    use serde_json::json;

    let dir = tempfile::tempdir()?;
    let pid_file = dir.path().join("gobby.pid");
    let lock = pid_file.with_extension("pid.lock");
    let mut record = json!({
        "state": "transitioning", "role": null, "generation": 7,
        "reservation": {"backend": "systemd", "nonce": "stop-not-settled-local", "stopped": null},
    });
    let old = encode_record(&record)?;
    record["reservation"]["client"] = json!({"pid":42,"birth_time_bits":1234});
    let new = encode_record(&record)?;
    let cut = old.len() / 2;
    let mut torn = new[..cut].to_vec();
    torn.extend_from_slice(&old[cut..]);
    let mut trailing = new;
    trailing.push(b' ');
    for bytes in [torn, trailing] {
        std::fs::write(&lock, &bytes)?;
        assert!(claim_pid_file(&pid_file, Role::Daemon)?.is_none());
        let outcome = recover_service_stop_hold(&pid_file, |_| Ok(true))?;
        assert_eq!(outcome, ServiceStopRecovery::Unsettled);
        assert_eq!(std::fs::read(&lock)?, bytes);
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn an_unproven_manager_route_is_never_queried_or_cleared() -> anyhow::Result<()> {
    use gobby_core::pid_file::{
        Role, ServiceStopRecovery, claim_pid_file, recover_service_stop_hold,
    };
    use serde_json::json;

    let dir = tempfile::tempdir()?;
    let pid_file = dir.path().join("gobby.pid");
    let lock = pid_file.with_extension("pid.lock");
    for marker in ["stop-not-settled", "unrecognized-stop-hold"] {
        let bytes = encode_record(&json!({
            "state": "transitioning", "role": null, "generation": 7,
            "reservation": {"backend": "systemd", "nonce": marker, "stopped": null},
        }))?;
        std::fs::write(&lock, &bytes)?;
        let mut queried = false;
        let result = recover_service_stop_hold(&pid_file, |_| {
            queried = true;
            Ok(true)
        })?;
        assert_eq!(result, ServiceStopRecovery::Unsettled);
        assert!(!queried, "the original manager route was not proved");
        assert!(claim_pid_file(&pid_file, Role::Daemon)?.is_none());
        assert_eq!(std::fs::read(&lock)?, bytes);
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_proved_route_can_recover_before_a_client_was_released() -> anyhow::Result<()> {
    use gobby_core::pid_file::{ServiceStopRecovery, recover_service_stop_hold};
    use serde_json::json;

    let dir = tempfile::tempdir()?;
    let pid_file = dir.path().join("gobby.pid");
    let lock = pid_file.with_extension("pid.lock");
    let bytes = encode_record(&json!({
        "state": "transitioning", "role": null, "generation": 7,
        "reservation": {"backend": "systemd", "nonce": "stop-not-settled-local", "stopped": null},
    }))?;
    std::fs::write(&lock, bytes)?;
    let result = recover_service_stop_hold(&pid_file, |backend| Ok(backend == "systemd"))?;
    assert_eq!(result, ServiceStopRecovery::Cleared);
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_changed_boot_id_does_not_erase_an_unsettled_stop() -> anyhow::Result<()> {
    use gobby_core::pid_file::{
        Role, claim_pid_file, convert_or_acquire_service_claim, current_boot_id, encode_record,
        reservation_is_live, reserve_service_start,
    };
    use serde_json::json;

    let dir = tempfile::tempdir()?;
    let pid_file = dir.path().join("gobby.pid");
    let lock_file = pid_file.with_extension("pid.lock");
    let nonce_path = pid_file.with_extension("pid.service-nonce");
    let hold = json!({
        "backend": "systemd",
        "nonce": "stop-not-settled",
        "nonce_path": &nonce_path,
        "issued_at": 0.0,
        "boot_id": "another-boot-observation",
        "age_bound_seconds": i64::MAX,
        "stopped": null,
    });
    assert!(!reservation_is_live(
        Some(&hold),
        1_800_000_045.0,
        current_boot_id()
    ));
    let record = encode_record(&json!({
        "version": 1,
        "state": "transitioning",
        "role": null,
        "generation": 1,
        "reservation": hold,
    }))?;
    std::fs::write(&lock_file, &record)?;

    assert!(claim_pid_file(&pid_file, Role::Daemon)?.is_none());
    assert!(reserve_service_start(&pid_file, "systemd").is_err());
    assert!(convert_or_acquire_service_claim(&pid_file, Some(&nonce_path)).is_err());
    assert_eq!(std::fs::read(lock_file)?, record);
    assert!(!nonce_path.exists());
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
