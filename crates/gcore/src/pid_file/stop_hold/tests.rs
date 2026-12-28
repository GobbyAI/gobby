use std::{fs, io, path::Path};

use super::super::{
    PidFileClaim, ProbeState, Role, claim_pid_file, convert_or_acquire_service_claim,
    decode_record, encode_record, probe_daemon_lock,
};
use super::{
    ServiceStopRecovery, UNSETTLED_SERVICE_STOP, parse_boot_session_id, recover_stop_hold,
};

const BOOT: &str = "99999999-9999-4999-8999-999999999999";
const EARLIER_BOOT: &str = "11111111-1111-4111-8111-111111111111";

fn hold_bytes(pid_file: &Path, boot_id: Option<&str>) -> io::Result<Vec<u8>> {
    let mut owner = claim_pid_file(pid_file, Role::Maintenance)?.expect("maintenance");
    owner.begin_service_stop("launchd", None)?;
    drop(owner);
    let before = fs::read(pid_file.with_extension("pid.lock"))?;
    let mut record = decode_record(&before).expect("stop hold");
    let mut reservation: serde_json::Value = serde_json::from_str(record["reservation"].get())?;
    if let Some(boot_id) = boot_id {
        reservation["boot_session_id"] = serde_json::json!(boot_id);
    } else {
        reservation
            .as_object_mut()
            .expect("reservation object")
            .remove("boot_session_id");
    }
    record.insert(
        "reservation".into(),
        serde_json::value::to_raw_value(&reservation)?,
    );
    let bytes = encode_record(&record)?;
    let lock = pid_file.with_extension("pid.lock");
    fs::write(&lock, &bytes)?;
    let parsed = decode_record(&fs::read(&lock)?).expect("seeded stop hold must decode");
    let payload: serde_json::Value = serde_json::from_str(parsed["reservation"].get())?;
    assert_eq!(payload["boot_session_id"].as_str(), boot_id);
    assert_eq!(probe_daemon_lock(pid_file)?, ProbeState::Transitioning);
    Ok(bytes)
}

fn autonomous_start(
    pid_file: &Path,
    boot: Option<&str>,
    manager_settled: impl FnOnce(&str) -> io::Result<bool>,
) -> io::Result<PidFileClaim> {
    let boot = || boot.and_then(parse_boot_session_id);
    if recover_stop_hold(pid_file, Some(&boot), manager_settled)? == ServiceStopRecovery::Unsettled
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            UNSETTLED_SERVICE_STOP,
        ));
    }
    convert_or_acquire_service_claim(
        pid_file,
        Some(&pid_file.with_extension("pid.service-nonce")),
    )
}

#[test]
fn a_manager_start_clears_an_exact_prior_boot_hold() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let pid_file = home.path().join("gobby.pid");
    hold_bytes(&pid_file, Some(EARLIER_BOOT))?;
    let claim = autonomous_start(&pid_file, Some(BOOT), |backend| {
        assert_eq!(backend, "launchd");
        Ok(true)
    })?;
    assert_eq!(probe_daemon_lock(&pid_file)?, ProbeState::Daemon);
    drop(claim);
    Ok(())
}

#[test]
fn a_manager_start_keeps_an_unproven_hold() -> io::Result<()> {
    for (saved, current) in [
        (Some(BOOT), Some(BOOT)),
        (Some("malformed"), Some(BOOT)),
        (None, Some(BOOT)),
        (Some(EARLIER_BOOT), None),
        (Some(EARLIER_BOOT), Some("malformed")),
    ] {
        let home = tempfile::tempdir()?;
        let pid_file = home.path().join("gobby.pid");
        let before = hold_bytes(&pid_file, saved)?;
        let result = autonomous_start(&pid_file, current, |_| {
            panic!("an unproven reboot must not query the manager");
        });
        assert!(result.is_err(), "saved {saved:?}, current {current:?}");
        assert_eq!(fs::read(pid_file.with_extension("pid.lock"))?, before);
    }
    Ok(())
}

#[test]
fn a_manager_start_keeps_the_hold_without_manager_settlement() -> io::Result<()> {
    for settled in [Ok(false), Err(io::ErrorKind::TimedOut.into())] {
        let home = tempfile::tempdir()?;
        let pid_file = home.path().join("gobby.pid");
        let before = hold_bytes(&pid_file, Some(EARLIER_BOOT))?;
        let mut queried = false;
        let result = autonomous_start(&pid_file, Some(BOOT), |_| {
            queried = true;
            settled
        });
        assert!(result.is_err());
        assert_eq!(fs::read(pid_file.with_extension("pid.lock"))?, before);
        assert!(queried, "proven reboot must reach the manager query");
    }
    Ok(())
}

#[test]
fn a_manager_start_preserves_a_hold_replaced_during_settlement() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let pid_file = home.path().join("gobby.pid");
    let lock = pid_file.with_extension("pid.lock");
    let before = hold_bytes(&pid_file, Some(EARLIER_BOOT))?;
    let replacement = hold_bytes(&home.path().join("other.pid"), Some(EARLIER_BOOT))?;
    assert_ne!(before, replacement);
    let result = autonomous_start(&pid_file, Some(BOOT), |_| {
        fs::write(&lock, &replacement)?;
        Ok(true)
    });
    assert!(result.is_err());
    assert_eq!(fs::read(&lock)?, replacement);
    Ok(())
}

#[test]
fn a_manager_start_keeps_the_hold_when_another_pid_is_live() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let pid_file = home.path().join("gobby.pid");
    let before = hold_bytes(&pid_file, Some(EARLIER_BOOT))?;
    // SAFETY: getppid takes no arguments and only observes process identity.
    let other = unsafe { libc::getppid() };
    assert!(other > 0);
    fs::write(&pid_file, format!("{other}\n"))?;
    let result = autonomous_start(&pid_file, Some(BOOT), |_| {
        panic!("a live competing PID must prevent the manager query");
    });
    assert!(result.is_err());
    assert_eq!(fs::read(pid_file.with_extension("pid.lock"))?, before);
    Ok(())
}
