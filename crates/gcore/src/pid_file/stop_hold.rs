//! A stop request can outlive its manager client. Record it before dispatch so
//! every startup path can refuse it until recovery proves settlement.

use super::{PidRecord, record_value};
use serde_json::{Value, json};
use std::fs::File;
use std::io;

#[cfg(unix)]
use super::{
    CheckedDaemonIdentity, LockFile, PidFileClaim, ProcessObservation, Role, checked_daemon,
    current_boot_id, invalid, next_generation, now, other_pid_alive, platform, read_lock_bytes,
    read_record, role_record, suffixed, try_lock, write_record, write_role,
};
#[cfg(unix)]
use serde_json::value::to_raw_value;
#[cfg(unix)]
use std::{fs::OpenOptions, path::Path};

pub const UNSETTLED_SERVICE_STOP: &str =
    "Service stop incomplete: the stop is unsettled. Run `gobby stop` to check and clear the hold.";

fn hold_payload(record: &PidRecord) -> Option<Value> {
    (record_value(record, "state") == Some(json!("transitioning")))
        .then(|| record_value(record, "reservation"))
        .flatten()
        .filter(|payload| !payload.is_null())
}

pub(super) fn refuses_start(file: &File, record: Option<&PidRecord>) -> io::Result<bool> {
    match record {
        Some(record) => Ok(hold_payload(record).is_some()),
        None => Ok(file.metadata()?.len() != 0),
    }
}

#[cfg(unix)]
pub(super) fn read_startable(file: &mut File) -> io::Result<Option<PidRecord>> {
    let record = read_record(file)?;
    if refuses_start(file, record.as_ref())? {
        return Err(invalid(UNSETTLED_SERVICE_STOP));
    }
    Ok(record)
}

#[cfg(unix)]
fn stopped_process_is_gone(stopped: &CheckedDaemonIdentity) -> bool {
    match platform::observe(stopped.pid) {
        ProcessObservation::Gone | ProcessObservation::Exited => true,
        ProcessObservation::Live => checked_daemon::live_birth_time_bits(stopped.pid)
            .is_some_and(|birth| birth != stopped.birth_time_bits),
        ProcessObservation::Indeterminate => false,
    }
}

#[cfg(unix)]
pub(super) fn matches_stopped_daemon(
    record: Option<&PidRecord>,
    stopped: &CheckedDaemonIdentity,
) -> bool {
    record.is_some_and(|record| {
        record_value(record, "state") == Some(json!("daemon"))
            && record_value(record, "role") == Some(json!("daemon"))
            && record_value(record, "reservation") == Some(Value::Null)
            && record_value(record, "pid") == Some(json!(stopped.pid))
            && record_value(record, "boot_id") == Some(json!(stopped.boot_id))
            && record.get("generation").map(|raw| raw.get()) == Some(stopped.generation.as_str())
            && record_value(record, checked_daemon::BIRTH_TIME_KEY)
                == Some(json!(stopped.birth_time_bits))
            && stopped_process_is_gone(stopped)
    })
}

#[cfg(unix)]
const STOP_MARKER: &str = "stop-not-settled";

#[cfg(unix)]
pub struct ServiceStopHold {
    snapshot: Vec<u8>,
    stopped: Option<CheckedDaemonIdentity>,
}

#[cfg(unix)]
impl PidFileClaim {
    pub fn begin_service_stop(
        &mut self,
        backend: &str,
        stopped: Option<&CheckedDaemonIdentity>,
    ) -> io::Result<ServiceStopHold> {
        let file = self
            .file
            .as_mut()
            .filter(|_| self.role == Role::Maintenance)
            .ok_or_else(|| invalid("service stop requires maintenance"))?;
        read_startable(file)?;
        let nonce_path = suffixed(&self.pid_file, ".service-nonce");
        let nonce_path = nonce_path
            .to_str()
            .ok_or_else(|| invalid("service nonce path is not UTF-8"))?;
        // Python recognizes a transitioning reservation. The hold never issues a
        // nonce file, and native startup never expires it by time or boot ID.
        let payload = json!({
            "backend": backend, "nonce": STOP_MARKER, "nonce_path": nonce_path,
            "issued_at": now(), "boot_id": current_boot_id(),
            "age_bound_seconds": i64::MAX, "stopped": stopped,
        });
        let mut record = role_record("transitioning", &self.generation, Value::Null)?;
        record.insert(
            "reservation".into(),
            to_raw_value(&payload).map_err(io::Error::other)?,
        );
        write_record(file, &record)?;
        Ok(ServiceStopHold {
            snapshot: read_lock_bytes(file)?,
            stopped: stopped.cloned(),
        })
    }

    pub fn finish_service_stop(&mut self, hold: ServiceStopHold) -> io::Result<()> {
        let file = self
            .file
            .as_mut()
            .filter(|_| self.role == Role::Maintenance)
            .ok_or_else(|| invalid("service stop requires maintenance"))?;
        if !hold.can_clear(file, &self.pid_file)? {
            return Err(invalid(UNSETTLED_SERVICE_STOP));
        }
        write_role(file, Role::Maintenance, &self.generation, Value::Null)
    }
}

#[cfg(unix)]
impl ServiceStopHold {
    fn can_clear(&self, file: &mut File, pid_file: &Path) -> io::Result<bool> {
        Ok(self.stopped.as_ref().is_none_or(stopped_process_is_gone)
            && !other_pid_alive(pid_file)
            && read_lock_bytes(file)? == self.snapshot)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceStopRecovery {
    NoHold,
    Cleared,
    Unsettled,
}

#[cfg(unix)]
pub fn recover_service_stop_hold(
    pid_file: &Path,
    settled: impl FnOnce(&str) -> io::Result<bool>,
) -> io::Result<ServiceStopRecovery> {
    use ServiceStopRecovery::{Cleared, NoHold, Unsettled};

    let mut file = match OpenOptions::new()
        .read(true)
        .write(true)
        .open(suffixed(pid_file, ".lock"))
    {
        Ok(file) => LockFile(file),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(NoHold),
        Err(error) => return Err(error),
    };
    let locked = try_lock(&file)?;
    let snapshot = read_lock_bytes(&mut file)?;
    let record = super::decode_record(&snapshot);
    if record.is_none() && !snapshot.is_empty() {
        return Ok(Unsettled);
    }
    let Some(payload) = record.as_ref().and_then(hold_payload) else {
        return Ok(NoHold);
    };
    let (Some(backend), Some(STOP_MARKER), Some(stopped)) = (
        payload.get("backend").and_then(Value::as_str),
        payload.get("nonce").and_then(Value::as_str),
        payload.get("stopped"),
    ) else {
        return Ok(Unsettled);
    };
    let Ok(stopped) = serde_json::from_value(stopped.clone()) else {
        return Ok(Unsettled);
    };
    let hold = ServiceStopHold { snapshot, stopped };
    if !locked
        || !hold.can_clear(&mut file, pid_file)?
        || !settled(backend).unwrap_or(false)
        || !hold.can_clear(&mut file, pid_file)?
    {
        return Ok(Unsettled);
    }
    write_role(
        &mut file,
        Role::Maintenance,
        &next_generation(&record),
        Value::Null,
    )?;
    Ok(Cleared)
}
