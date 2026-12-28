//! A stop request can outlive its manager client. Record it before dispatch so
//! every startup path can refuse it until recovery proves settlement.

use super::{PidRecord, record_value};
use serde_json::{Value, json};
use std::fs::File;
use std::io;

#[cfg(unix)]
use super::{
    CheckedDaemonIdentity, LockFile, PidFileClaim, ProcessObservation, Role, checked_daemon,
    current_boot_id, encode_record, invalid, next_generation, now, other_pid_alive, platform,
    read_lock_bytes, read_record, role_record, suffixed, try_lock, write_record, write_role,
};
#[cfg(unix)]
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use serde_json::value::to_raw_value;

#[cfg(all(test, unix))]
mod tests;
#[cfg(unix)]
use std::{
    fs::OpenOptions,
    io::{Seek, SeekFrom, Write},
    os::unix::fs::MetadataExt,
    path::Path,
};

#[cfg(unix)]
use uuid::Uuid;

pub const UNSETTLED_SERVICE_STOP: &str = "Service stop incomplete: the stop is unsettled. Run `gobby stop` to check whether the hold can be cleared.";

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
    process_has_exited(stopped.pid)
}

#[cfg(unix)]
fn process_has_exited(pid: u32) -> bool {
    pid != 0
        && matches!(
            platform::observe(pid),
            ProcessObservation::Gone | ProcessObservation::Exited
        )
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
const STOP_MARKER: &str = "stop-not-settled-local";

#[cfg(unix)]
pub struct ServiceStopHold {
    snapshot: Vec<u8>,
    stopped: Option<CheckedDaemonIdentity>,
    client: Option<StopClient>,
}

#[cfg(unix)]
#[derive(Deserialize, Serialize)]
struct StopClient {
    pid: u32,
    birth_time_bits: u64,
}

#[cfg(unix)]
impl StopClient {
    fn has_exited(&self) -> bool {
        let birth = f64::from_bits(self.birth_time_bits);
        // A changed birth on an occupied PID alone is insufficient: the Linux
        // epoch observation can shift when wall time is adjusted.
        birth.is_finite() && birth > 0.0 && process_has_exited(self.pid)
    }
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
        let mut payload = json!({
            "backend": backend, "nonce": STOP_MARKER, "nonce_path": nonce_path,
            "issued_at": now(), "boot_id": current_boot_id(),
            "age_bound_seconds": i64::MAX, "stopped": stopped,
        });
        if let Some(boot_session_id) = kernel_boot_session_id() {
            payload["boot_session_id"] = json!(boot_session_id.to_string());
        }
        let mut record = role_record("transitioning", &self.generation, Value::Null)?;
        record.insert(
            "reservation".into(),
            to_raw_value(&payload).map_err(io::Error::other)?,
        );
        write_record(file, &record)?;
        Ok(ServiceStopHold {
            snapshot: read_lock_bytes(file)?,
            stopped: stopped.cloned(),
            client: None,
        })
    }

    /// Attach the checked submission client before its pipe is released.
    pub fn publish_service_stop_client(
        &mut self,
        hold: &mut ServiceStopHold,
        pid: u32,
        birth_time_bits: u64,
    ) -> io::Result<()> {
        let file = self
            .file
            .as_mut()
            .filter(|_| self.role == Role::Maintenance)
            .ok_or_else(|| invalid("service stop requires maintenance"))?;
        if hold.client.is_some()
            || read_lock_bytes(file)? != hold.snapshot
            || checked_daemon::live_birth_time_bits(pid) != Some(birth_time_bits)
        {
            return Err(invalid(UNSETTLED_SERVICE_STOP));
        }
        let mut record =
            super::decode_record(&hold.snapshot).ok_or_else(|| invalid(UNSETTLED_SERVICE_STOP))?;
        let mut payload = hold_payload(&record).ok_or_else(|| invalid(UNSETTLED_SERVICE_STOP))?;
        let client = StopClient {
            pid,
            birth_time_bits,
        };
        payload
            .as_object_mut()
            .ok_or_else(|| invalid(UNSETTLED_SERVICE_STOP))?
            .insert(
                "client".into(),
                serde_json::to_value(&client).map_err(io::Error::other)?,
            );
        record.insert(
            "reservation".into(),
            to_raw_value(&payload).map_err(io::Error::other)?,
        );
        let bytes = encode_record(&record)?;
        // Keep this inode and never create an empty interval. A torn update
        // leaves nonempty unverifiable bytes, which cannot authorize startup.
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&bytes)?;
        file.set_len(bytes.len() as u64)?;
        file.sync_all()?;
        hold.snapshot = bytes;
        hold.client = Some(client);
        Ok(())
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
            && self.client.as_ref().is_none_or(StopClient::has_exited)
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
    recover_stop_hold(pid_file, None, settled)
}

/// Recovers a previous boot's hold during a manager-owned daemon launch.
/// The caller must verify the saved manager owns this exact starting process.
#[cfg(unix)]
pub fn recover_service_stop_hold_on_start(
    pid_file: &Path,
    settled: impl FnOnce(&str) -> io::Result<bool>,
) -> io::Result<ServiceStopRecovery> {
    recover_stop_hold(pid_file, Some(&kernel_boot_session_id), settled)
}

#[cfg(unix)]
fn parse_boot_session_id(value: &str) -> Option<Uuid> {
    let parsed = Uuid::parse_str(value).ok()?;
    (!parsed.is_nil() && parsed.hyphenated().to_string().eq_ignore_ascii_case(value))
        .then_some(parsed)
}

#[cfg(target_os = "macos")]
fn kernel_boot_session_id() -> Option<Uuid> {
    let mut bytes = [0_u8; 64];
    let mut len = bytes.len();
    // SAFETY: sysctlbyname writes into the sized stack buffer and updates len.
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            bytes.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return None;
    }
    let value = bytes.get(..len)?.strip_suffix(&[0])?;
    parse_boot_session_id(std::str::from_utf8(value).ok()?)
}

#[cfg(target_os = "linux")]
fn kernel_boot_session_id() -> Option<Uuid> {
    let value = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    parse_boot_session_id(value.trim_end_matches('\n'))
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn kernel_boot_session_id() -> Option<Uuid> {
    None
}

#[cfg(unix)]
fn recover_stop_hold(
    pid_file: &Path,
    startup_boot: Option<&dyn Fn() -> Option<Uuid>>,
    settled: impl FnOnce(&str) -> io::Result<bool>,
) -> io::Result<ServiceStopRecovery> {
    use ServiceStopRecovery::{Cleared, NoHold, Unsettled};

    let lock_path = suffixed(pid_file, ".lock");
    let mut file = match OpenOptions::new().read(true).write(true).open(&lock_path) {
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
    let Some(record) = record else {
        return Ok(Unsettled);
    };
    if encode_record(&record)? != snapshot {
        return Ok(Unsettled);
    }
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
    let client = match payload.get("client") {
        None => None,
        Some(identity) => match serde_json::from_value(identity.clone()) {
            Ok(client) => Some(client),
            Err(_) => return Ok(Unsettled),
        },
    };
    let hold = ServiceStopHold {
        snapshot,
        stopped,
        client,
    };
    if !locked || !hold.can_clear(&mut file, pid_file)? {
        return Ok(Unsettled);
    }
    if let Some(current_boot) = startup_boot {
        let saved_boot = payload
            .get("boot_session_id")
            .and_then(Value::as_str)
            .and_then(parse_boot_session_id);
        if !matches!((saved_boot, current_boot()), (Some(saved), Some(current)) if saved != current)
        {
            return Ok(Unsettled);
        }
    }
    if !settled(backend)? || !hold.can_clear(&mut file, pid_file)? {
        return Ok(Unsettled);
    }
    if startup_boot.is_some() {
        // An atomic path replacement can leave the locked inode's bytes intact.
        let held = file.metadata()?;
        if !std::fs::symlink_metadata(lock_path)
            .is_ok_and(|current| current.dev() == held.dev() && current.ino() == held.ino())
        {
            return Ok(Unsettled);
        }
    }
    write_role(
        &mut file,
        Role::Maintenance,
        &next_generation(&Some(record)),
        Value::Null,
    )?;
    Ok(Cleared)
}
