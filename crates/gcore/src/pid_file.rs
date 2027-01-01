//! Singleton protocol shared with Python's offline exclusion tooling. Direct and
//! maintenance claims, probes and liveness run on Unix and Windows; service
//! reservations and their nonce files stay Unix-only until the Windows service start
//! owns native nonce handling.
//!
//! Operations are synchronous, bounded local filesystem work. Lifecycle callers
//! must run them outside async executor threads. A claim owns its flock descriptor;
//! only a maintenance producer hands it to one verified child ([`adopt_inherited_claim`]).
//! Dropping/releasing preserves the PID record, as
//! Python does, and never removes another owner's lock file. Dropping a held daemon
//! claim also removes `gobby.pid` while the flock is still held, but only when it
//! names this process, as Python's exit cleanup does.
//!
//! A spawned child holds a copy of every open description until it execs, so closing alone
//! would leave the flock held by a child this process is still starting. Every lock description
//! this process opens is therefore a [`LockFile`], which unlocks the description before it
//! closes. An inherited or validation-only description is never wrapped in that unlocking owner.
//! A producer handing its description to a child detaches by close alone. An adopted
//! description becomes an owned claim only after acceptance.

mod checked_daemon;
mod inheritance;
#[cfg(unix)]
pub mod maintenance_at;
pub mod platform;
mod record;
mod stop_hold;

pub use checked_daemon::{
    CheckedDaemonIdentity, ProcessPresence, read_checked_daemon, recorded_daemon_generation,
};
pub use inheritance::{
    InheritedClaimError, InheritedClaimInput, LOCK_FD_ENV, LOCK_GENERATION_ENV, LOCK_ROLE_ENV,
    adopt_inherited_claim,
};
#[cfg(unix)]
pub use record::ServiceReservation;
pub use record::{PidRecord, ProbeState, Role, decode_record, encode_record};
#[cfg(unix)]
pub use stop_hold::{
    ServiceStopHold, recover_service_stop_hold, recover_service_stop_hold_on_start,
};
pub use stop_hold::{ServiceStopRecovery, UNSETTLED_SERVICE_STOP};

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::fd::{AsRawFd, RawFd};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use num_bigint::{BigInt, Sign};
use platform::ProcessObservation;
#[cfg(unix)]
use rand::{RngCore, rngs::OsRng};
#[cfg(unix)]
use record::hex;
use serde_json::value::{RawValue, to_raw_value};
use serde_json::{Value, json};

use crate::durable_file::try_exclusive_lock as try_lock;

#[cfg(unix)]
pub const SERVICE_LAUNCH_ENV: &str = "GOBBY_SERVICE_LAUNCH";
#[cfg(unix)]
pub const SERVICE_NONCE_ENV: &str = "GOBBY_SERVICE_NONCE";
const AGE_BOUND: i64 = 30;

/// A lock description this process opened itself. Dropping it unlocks the description, then
/// closes it, so the flock ends here even while a child still holds a copy. Windows handles
/// are opened non-inheritable and their byte-range lock ends when the handle closes.
struct LockFile(File);

impl std::ops::Deref for LockFile {
    type Target = File;
    fn deref(&self) -> &File {
        &self.0
    }
}

impl std::ops::DerefMut for LockFile {
    fn deref_mut(&mut self) -> &mut File {
        &mut self.0
    }
}

impl LockFile {
    /// Closes the description without unlocking it, so a child holding a copy keeps the lock.
    fn close_only(self) {
        let this = std::mem::ManuallyDrop::new(self);
        // SAFETY: `this` is never used or dropped again, so the File is moved out exactly once
        // and its own drop is the only close.
        drop(unsafe { std::ptr::read(&this.0) });
    }
}

#[cfg(unix)]
impl Drop for LockFile {
    fn drop(&mut self) {
        // SAFETY: the owned File keeps the descriptor valid for this syscall. Unlocking a
        // description that holds no lock is a no-op; any error is ignored and the close follows.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

pub struct PidFileClaim {
    file: Option<LockFile>,
    pid_file: PathBuf,
    pub role: Role,
    pub generation: BigInt,
}

impl PidFileClaim {
    /// Exposed for diagnostics, never for inheritance or ownership transfer.
    #[cfg(unix)]
    pub fn fileno(&self) -> Option<RawFd> {
        self.file.as_ref().map(|file| file.as_raw_fd())
    }

    /// Idempotent. Dropping the owned [`LockFile`] unlocks and closes it.
    pub fn release(&mut self) {
        self.file.take();
    }

    /// Hands the lock to the child that inherited this description: closes this process's
    /// copy without unlocking it and removes nothing. Call it only after the child has
    /// published itself at the next generation.
    pub fn detach(mut self) {
        if let Some(file) = self.file.take() {
            file.close_only();
        }
    }

    /// Publish a service reservation while still holding exclusion, then release.
    /// On failure the claim remains held; nonce cleanup touches only a minted nonce.
    #[cfg(unix)]
    pub fn into_service_reservation(&mut self, backend: &str) -> io::Result<ServiceReservation> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| invalid("claim is released"))?;
        let record = clear_stale(stop_hold::read_startable(file)?);
        if reservation_is_live(reservation(&record).as_ref(), now(), current_boot_id()) {
            return Err(invalid("a service start reservation is already live"));
        }
        let view = mint_reservation(file, &self.pid_file, backend, &next_generation(&record))?;
        self.release();
        Ok(view)
    }
}

impl Drop for PidFileClaim {
    /// Runs before the descriptor field drops, so no successor can claim and write its own
    /// `gobby.pid` in between. A released claim (a service reservation) removes nothing.
    fn drop(&mut self) {
        if self.file.is_some() && self.role == Role::Daemon && names_this_process(&self.pid_file) {
            // Best effort, as Python's cleanup: a failed unlink leaves the record readable.
            let _ = fs::remove_file(&self.pid_file);
        }
    }
}

/// Longest `gobby.pid` text read as a PID record; anything longer is not this process's record.
const PID_RECORD_MAX: u64 = 64;

/// Bounded so it can never stall while the flock is held: the leaf must be a regular file before
/// it is opened (a FIFO is never opened), the open neither follows a symlink nor waits, and at
/// most one byte past a PID record is read.
fn names_this_process(pid_file: &Path) -> bool {
    bounded_pid(pid_file) == Some(std::process::id())
}

fn bounded_pid(pid_file: &Path) -> Option<u32> {
    if !fs::symlink_metadata(pid_file).is_ok_and(is_pid_record) {
        return None;
    }
    read_bounded_pid(platform::open_regular_read(pid_file).ok()?)
}

fn is_pid_record(metadata: fs::Metadata) -> bool {
    metadata.is_file() && metadata.len() <= PID_RECORD_MAX
}

fn read_bounded_pid(file: File) -> Option<u32> {
    if !file.metadata().is_ok_and(is_pid_record) {
        return None;
    }
    let mut text = String::new();
    file.take(PID_RECORD_MAX + 1)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() as u64 > PID_RECORD_MAX {
        return None;
    }
    text.trim().parse::<u32>().ok().filter(|pid| *pid > 0)
}

#[cfg(unix)]
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

/// The same boot identity used by Python; cached for the life of this process.
pub fn current_boot_id() -> &'static str {
    static BOOT: OnceLock<String> = OnceLock::new();
    BOOT.get_or_init(|| {
        if cfg!(windows) {
            return platform::select_boot_identity(true, "").into();
        }
        if let Ok(value) = fs::read_to_string("/proc/sys/kernel/random/boot_id") {
            return if value.trim().is_empty() {
                "boot:unknown".into()
            } else {
                value.trim().into()
            };
        }
        #[cfg(target_os = "macos")]
        {
            // sysctlbyname avoids a subprocess and reproduces `sysctl -n kern.boottime`.
            let mut boot = std::mem::MaybeUninit::<libc::timeval>::uninit();
            let mut size = std::mem::size_of::<libc::timeval>();
            // SAFETY: the name is NUL terminated; boot and size point to writable
            // storage of the advertised size. A successful call initializes boot.
            let result = unsafe {
                libc::sysctlbyname(
                    c"kern.boottime".as_ptr(),
                    boot.as_mut_ptr().cast(),
                    &mut size,
                    std::ptr::null_mut(),
                    0,
                )
            };
            if result == 0 && size == std::mem::size_of::<libc::timeval>() {
                // SAFETY: successful sysctl filled the entire timeval above.
                let boot = unsafe { boot.assume_init() };
                return format!(
                    "{{ sec = {}, usec = {} }} {}",
                    boot.tv_sec,
                    boot.tv_usec,
                    boot_time_text(boot.tv_sec)
                );
            }
        }
        "boot:unknown".into()
    })
}

#[cfg(target_os = "macos")]
fn boot_time_text(seconds: libc::time_t) -> String {
    let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
    let mut buffer = [0_u8; 64];
    // SAFETY: localtime_r initializes tm on success; strftime writes at most
    // buffer.len() bytes and receives a valid initialized tm and C format.
    let count = unsafe {
        if libc::localtime_r(&seconds, tm.as_mut_ptr()).is_null() {
            return String::new();
        }
        libc::strftime(
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            c"%a %b %e %T %Y".as_ptr(),
            tm.as_ptr(),
        )
    };
    String::from_utf8_lossy(&buffer[..count]).into_owned()
}

fn open_lock(pid_file: &Path) -> io::Result<LockFile> {
    // std sets CLOEXEC atomically on Unix, including descriptors opened by
    // concurrent threads while another thread launches a process, and opens Windows
    // handles non-inheritable.
    platform::owner_only(
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false),
    )
    .open(suffixed(pid_file, ".lock"))
    .map(LockFile)
}

fn read_record(file: &mut File) -> io::Result<Option<PidRecord>> {
    Ok(decode_record(&read_lock_bytes(file)?))
}

fn read_lock_bytes(file: &mut File) -> io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(0))?;
    let mut raw = Vec::new();
    file.read_to_end(&mut raw)?;
    Ok(raw)
}

fn write_record(file: &mut File, record: &PidRecord) -> io::Result<()> {
    let raw = encode_record(record)?;
    file.seek(SeekFrom::Start(0))?;
    file.set_len(0)?;
    file.write_all(&raw)?;
    file.sync_all()
}

/// Standalone writers clear their record on failure before dropping the flock.
/// Admission refusals run first so another issuer's reservation stays intact.
/// Held-claim conversion deliberately does not use this failure boundary.
fn acquire_record<T>(
    file: &mut File,
    action: impl FnOnce(&mut File) -> io::Result<T>,
) -> io::Result<T> {
    match action(file) {
        Ok(value) => Ok(value),
        Err(error) => {
            // Match Python's best-effort truncate without masking the failure
            // that caused acquisition to unwind. Dropping the LockFile releases the flock.
            let _ = file.set_len(0).and_then(|()| file.sync_all());
            Err(error)
        }
    }
}

fn decimal_generation(text: &str) -> Option<BigInt> {
    let bytes = text.as_bytes();
    if bytes.is_empty()
        || (bytes.len() > 1 && bytes[0] == b'0')
        || !bytes.iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    text.parse().ok()
}

/// The record's generation, quoted or bare. Both readers accept only canonical nonnegative
/// ASCII decimal values, without any machine-word bound on the generation or its increment.
fn recorded_generation(record: &PidRecord) -> Option<BigInt> {
    let text = record.get("generation")?.get().trim();
    if text.starts_with('"') {
        decimal_generation(&serde_json::from_str::<String>(text).ok()?)
    } else {
        decimal_generation(text)
    }
}

fn next_generation(record: &Option<PidRecord>) -> BigInt {
    record
        .as_ref()
        .and_then(recorded_generation)
        .unwrap_or_default()
        + BigInt::from(1)
}

fn role_record(role: &str, generation: &BigInt, ack: Value) -> io::Result<PidRecord> {
    let mut record: PidRecord = serde_json::from_str(
        &serde_json::to_string(&json!({
            "version":1,"state":role,"role":role,"pid":std::process::id(),
            "boot_id":current_boot_id(),"reservation":null,"ack":ack
        }))
        .map_err(io::Error::other)?,
    )
    .map_err(io::Error::other)?;
    record.insert(
        "generation".into(),
        RawValue::from_string(generation.to_string()).map_err(io::Error::other)?,
    );
    if role == Role::Daemon.name()
        && let Some(birth) = checked_daemon::live_birth_time_bits(std::process::id())
    {
        record.insert(
            checked_daemon::BIRTH_TIME_KEY.into(),
            to_raw_value(&birth).map_err(io::Error::other)?,
        );
    }
    Ok(record)
}

fn write_role(file: &mut File, role: Role, generation: &BigInt, ack: Value) -> io::Result<()> {
    write_record(
        file,
        &role_record("transitioning", generation, Value::Null)?,
    )?;
    write_record(file, &role_record(role.name(), generation, ack)?)
}

fn write_pid(pid_file: &Path) -> io::Result<()> {
    let mut file = platform::owner_only(OpenOptions::new().write(true).create(true).truncate(true))
        .open(pid_file)?;
    file.write_all(std::process::id().to_string().as_bytes())?;
    file.sync_all()
}

/// Whether `gobby.pid` names another process that may still be running. An exited
/// (zombie) owner has released every singleton descriptor and does not block, as in
/// Python's `_pid_is_alive`; a process whose absence cannot be established does.
fn other_pid_alive(pid_file: &Path) -> bool {
    if fs::symlink_metadata(pid_file).is_ok_and(|metadata| !metadata.is_file()) {
        return true;
    }
    bounded_pid(pid_file).is_some_and(pid_blocks_claim)
}

fn pid_blocks_claim(pid: u32) -> bool {
    if i32::try_from(pid).is_err() || pid == std::process::id() {
        return false;
    }
    platform::blocks_claim(platform::observe(pid))
}

fn record_value(record: &PidRecord, key: &str) -> Option<Value> {
    serde_json::from_str(record.get(key)?.get()).ok()
}

fn reservation(record: &Option<PidRecord>) -> Option<Value> {
    record_value(record.as_ref()?, "reservation").filter(Value::is_object)
}

/// Freshness deliberately ignores the issuer PID, which may exit after minting.
pub fn reservation_is_live(payload: Option<&Value>, time: f64, boot: &str) -> bool {
    let Some(payload) = payload else {
        return false;
    };
    if payload.get("boot_id").and_then(Value::as_str) != Some(boot) {
        return false;
    }
    // bool is an int in Python. Numeric strings accept surrounding whitespace.
    let number = |v: &Value| match v {
        Value::Bool(value) => Some(u8::from(*value) as f64),
        Value::String(value) => value.trim().parse().ok(),
        _ => v.as_f64(),
    };
    let issued = match payload.get("issued_at") {
        None => 0.0,
        Some(value) => match number(value) {
            Some(issued) => issued,
            None => return false,
        },
    };
    let bound = match payload.get("age_bound_seconds") {
        None => AGE_BOUND as f64,
        Some(Value::String(s)) => match s.trim().parse::<i64>() {
            Ok(n) => n as f64,
            Err(_) => return false,
        },
        Some(v) => match number(v) {
            Some(n) if n.is_finite() => n.trunc(),
            _ => return false,
        },
    };
    time - issued < bound
}

fn clear_stale(mut record: Option<PidRecord>) -> Option<PidRecord> {
    if let Some(payload) = reservation(&record)
        && !reservation_is_live(Some(&payload), now(), current_boot_id())
    {
        if let (Some(path), Some(nonce)) =
            (payload["nonce_path"].as_str(), payload["nonce"].as_str())
        {
            unlink_matching_nonce(Path::new(path), nonce);
        }
        if let Some(record) = &mut record {
            record.insert(
                "reservation".into(),
                RawValue::from_string("null".into()).expect("JSON null is valid"),
            );
        }
    }
    record
}

pub fn claim_pid_file(pid_file: &Path, role: Role) -> io::Result<Option<PidFileClaim>> {
    Ok(match acquire_direct(pid_file, role)? {
        DirectClaim::Acquired(claim) => Some(claim),
        DirectClaim::LockHeld(_) | DirectClaim::Refused => None,
    })
}

/// Outcome of one direct acquisition attempt.
enum DirectClaim {
    Acquired(PidFileClaim),
    /// Another description holds the lock; the opened description is kept for inspection.
    LockHeld(LockFile),
    /// The lock was won, but a live reservation or prior PID refuses the claim. Nothing was written.
    Refused,
}

fn acquire_direct(pid_file: &Path, role: Role) -> io::Result<DirectClaim> {
    acquire_direct_with(pid_file, role, false, None)
}

fn acquire_direct_with(
    pid_file: &Path,
    role: Role,
    reject_unknown: bool,
    stopped: Option<&CheckedDaemonIdentity>,
) -> io::Result<DirectClaim> {
    acquire_direct_open(
        open_lock(pid_file)?,
        pid_file,
        role,
        reject_unknown,
        stopped,
        || Ok(other_pid_alive(pid_file)),
    )
}

fn acquire_direct_open(
    mut file: LockFile,
    pid_file: &Path,
    role: Role,
    reject_unknown: bool,
    stopped: Option<&CheckedDaemonIdentity>,
    other_pid_alive: impl FnOnce() -> io::Result<bool>,
) -> io::Result<DirectClaim> {
    if !try_lock(&file)? {
        return Ok(DirectClaim::LockHeld(file));
    }
    let record = read_record(&mut file)?;
    if stop_hold::refuses_start(&file, record.as_ref())? {
        return Ok(DirectClaim::Refused);
    }
    #[cfg(unix)]
    if let Some(stopped) = stopped
        && !stop_hold::matches_stopped_daemon(record.as_ref(), stopped)
    {
        return Ok(DirectClaim::Refused);
    }
    #[cfg(not(unix))]
    let _ = stopped;
    if reject_unknown {
        let unknown = match &record {
            None => file.metadata()?.len() != 0,
            Some(record) => {
                record_value(record, "state") == Some(json!("transitioning"))
                    || record_value(record, "role") == Some(json!("transitioning"))
            }
        };
        if unknown {
            return Ok(DirectClaim::Refused);
        }
    }
    let record = clear_stale(record);
    if reservation_is_live(reservation(&record).as_ref(), now(), current_boot_id())
        || other_pid_alive()?
    {
        return Ok(DirectClaim::Refused);
    }
    let generation = next_generation(&record);
    acquire_record(&mut file, |file| {
        write_role(file, role, &generation, Value::Null)?;
        if role == Role::Daemon {
            write_pid(pid_file)?;
        }
        Ok(())
    })?;
    Ok(DirectClaim::Acquired(PidFileClaim {
        file: Some(file),
        pid_file: pid_file.into(),
        role,
        generation,
    }))
}

/// Admit a service-manager mutation only if the locked record proves a stopped daemon.
///
/// An undecodable or transitional record may describe a partially completed shutdown.
/// The check runs under the same lock that publishes the maintenance claim.
#[cfg(unix)]
pub fn require_service_maintenance_claim(
    pid_file: &Path,
) -> Result<PidFileClaim, MaintenanceClaimError> {
    require_service_stop_claim(pid_file, None)
}

#[cfg(unix)]
pub fn require_service_stop_claim(
    pid_file: &Path,
    stopped: Option<&CheckedDaemonIdentity>,
) -> Result<PidFileClaim, MaintenanceClaimError> {
    match acquire_direct_with(pid_file, Role::Maintenance, true, stopped) {
        Ok(DirectClaim::Acquired(claim)) => Ok(claim),
        Ok(DirectClaim::LockHeld(_) | DirectClaim::Refused) => {
            Err(MaintenanceClaimError::Busy(MaintenanceBusy::Unverified))
        }
        Err(_) => Err(MaintenanceClaimError::Unavailable),
    }
}

/// Admission for a one-shot maintenance operation.
pub enum MaintenanceAdmission {
    /// A fresh maintenance claim; it releases when dropped, on every exit.
    Acquired(PidFileClaim),
    /// The caller's own unreleased daemon or maintenance claim already covers this PID path.
    /// The caller keeps that claim alive through the operation.
    HeldByThisProcess,
}

/// Why maintenance may not run. Neither variant carries text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MaintenanceClaimError {
    Busy(MaintenanceBusy),
    /// Lock inspection, open or publication failed; there is no owner evidence.
    Unavailable,
}

/// Who holds the singleton. Only a stable, fully checked daemon observation is verified.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MaintenanceBusy {
    VerifiedDaemon { pid: u32, generation: BigInt },
    Unverified,
}

/// Admits one maintenance operation. `held` is the caller's own claim, if any: an
/// unreleased daemon or maintenance claim for this exact `pid_file` admits without an open
/// or a write. A released claim or one for another path is ignored, unlike Python's
/// home-blind held-claim shortcut. Otherwise this acquires a maintenance claim with the
/// direct-claim rules and never touches `gobby.pid`.
pub fn require_maintenance_claim(
    pid_file: &Path,
    held: Option<&PidFileClaim>,
) -> Result<MaintenanceAdmission, MaintenanceClaimError> {
    if held.is_some_and(|claim| claim.file.is_some() && claim.pid_file == pid_file) {
        return Ok(MaintenanceAdmission::HeldByThisProcess);
    }
    match acquire_direct(pid_file, Role::Maintenance) {
        Ok(DirectClaim::Acquired(claim)) => Ok(MaintenanceAdmission::Acquired(claim)),
        Ok(DirectClaim::LockHeld(mut file)) => {
            let Some(candidate) = daemon_candidate(pid_file, &mut file) else {
                return Err(MaintenanceClaimError::Busy(MaintenanceBusy::Unverified));
            };
            // The owner must still hold the lock: a won lock means it changed hands, and a
            // failed lock inspection leaves no owner evidence.
            Err(match try_lock(&file) {
                Ok(false) => MaintenanceClaimError::Busy(candidate),
                Ok(true) => MaintenanceClaimError::Busy(MaintenanceBusy::Unverified),
                Err(_) => MaintenanceClaimError::Unavailable,
            })
        }
        Ok(DirectClaim::Refused) => Err(MaintenanceClaimError::Busy(MaintenanceBusy::Unverified)),
        Err(_) => Err(MaintenanceClaimError::Unavailable),
    }
}

/// Classifies a lock held by another description without writing. The record must be a
/// stable, checksummed daemon record of this boot with no reservation, a positive
/// generation, and a PID that `gobby.pid` names and that is positively running. Anything
/// unreadable (including held bytes a platform will not read), changing or unproven is
/// unverified. The caller rechecks that the lock is still held.
fn daemon_candidate(pid_file: &Path, file: &mut File) -> Option<MaintenanceBusy> {
    let raw = read_lock_bytes(file).ok()?;
    let record = decode_record(&raw)?;
    let (pid, generation) = daemon_record_identity(pid_file, &record)?;
    let again = read_lock_bytes(file).ok()?;
    (again == raw).then_some(MaintenanceBusy::VerifiedDaemon { pid, generation })
}

fn daemon_record_identity(pid_file: &Path, record: &PidRecord) -> Option<(u32, BigInt)> {
    let text = |key: &str| record_value(record, key);
    if text("state") != Some(json!("daemon"))
        || text("role") != Some(json!("daemon"))
        || text("reservation") != Some(Value::Null)
        || text("boot_id") != Some(json!(current_boot_id()))
    {
        return None;
    }
    let pid = u32::try_from(text("pid")?.as_u64()?)
        .ok()
        .filter(|pid| *pid > 0)?;
    let generation = decimal_generation(record.get("generation")?.get())
        .filter(|generation| generation.sign() == Sign::Plus)?;
    if bounded_pid(pid_file) != Some(pid) || platform::observe(pid) != ProcessObservation::Live {
        return None;
    }
    Some((pid, generation))
}

/// Reads a held lock without requiring write permission on its inode.
pub fn probe_daemon_lock(pid_file: &Path) -> io::Result<ProbeState> {
    let mut file = match File::open(suffixed(pid_file, ".lock")) {
        Ok(file) => LockFile(file),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(ProbeState::Absent),
        Err(error) => return Err(error),
    };
    let held = !try_lock(&file)?;
    let record = read_record(&mut file)?;
    let Some(record) = record else {
        return Ok(if file.metadata()?.len() == 0 && !held {
            ProbeState::Absent
        } else {
            ProbeState::Transitioning
        });
    };
    if record_value(&record, "state") == Some(json!("transitioning"))
        || record_value(&record, "role") == Some(json!("transitioning"))
    {
        return Ok(ProbeState::Transitioning);
    }
    if let Some(payload) = record_value(&record, "reservation").filter(Value::is_object) {
        return Ok(
            if reservation_is_live(Some(&payload), now(), current_boot_id()) {
                ProbeState::LiveReservation
            } else {
                ProbeState::StaleReservation
            },
        );
    }
    let role = record_value(&record, "role");
    Ok(match role.as_ref().and_then(Value::as_str) {
        Some("daemon") if held => ProbeState::Daemon,
        Some("maintenance") if held => ProbeState::Maintenance,
        _ if held => ProbeState::Transitioning,
        _ => ProbeState::Absent,
    })
}

/// Check readiness for the reservation issued by this particular start.
#[cfg(unix)]
pub fn service_start_acknowledged(
    pid_file: &Path,
    issued: &ServiceReservation,
) -> io::Result<bool> {
    let mut lock = match File::open(suffixed(pid_file, ".lock")) {
        Ok(file) => LockFile(file),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if try_lock(&lock)? {
        return Ok(false);
    }
    let Some(record) = read_record(&mut lock)? else {
        return Ok(false);
    };
    let Some((pid, _)) = daemon_record_identity(pid_file, &record) else {
        return Ok(false);
    };
    let Some(ack) = record_value(&record, "ack") else {
        return Ok(false);
    };
    let age = now() - issued.issued_at;
    Ok(issued.boot_id == current_boot_id()
        && (0.0..AGE_BOUND as f64).contains(&age)
        && ack.get("status").and_then(Value::as_str) == Some("converted")
        && ack.get("pid").and_then(Value::as_u64) == Some(u64::from(pid))
        && ack.get("nonce").and_then(Value::as_str) == Some(issued.nonce.as_str())
        && !try_lock(&lock)?)
}

/// Windows nonce files belong to the native Windows service start (task #26175); until it
/// lands a stale reservation is cleared in the record only.
#[cfg(windows)]
fn unlink_matching_nonce(_path: &Path, _nonce: &str) {}

#[cfg(unix)]
fn unlink_matching_nonce(path: &Path, nonce: &str) {
    // Python uses the same owner/mode/content validation as one-shot consume.
    let _ = consume_nonce(path, nonce);
}

#[cfg(unix)]
fn create_nonce(path: &Path, nonce: &str) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    let result = (|| {
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(nonce.as_bytes())?;
        file.sync_all()?;
        validate_nonce_owner(&fs::metadata(path)?)
    })();
    if result.is_err() {
        // Only unlink the inode created here, even if the path was replaced.
        if let (Ok(created), Ok(current)) = (file.metadata(), fs::symlink_metadata(path))
            && created.dev() == current.dev()
            && created.ino() == current.ino()
        {
            let _ = fs::remove_file(path);
        }
    }
    result
}

#[cfg(unix)]
fn validate_nonce_owner(info: &fs::Metadata) -> io::Result<()> {
    // SAFETY: getuid has no arguments or memory preconditions.
    if info.uid() != unsafe { libc::getuid() } || info.mode() & 0o7777 != 0o600 {
        return Err(invalid("nonce file failed owner/mode validation"));
    }
    Ok(())
}

#[cfg(unix)]
fn consume_nonce(path: &Path, expected: &str) -> io::Result<()> {
    validate_nonce_owner(&fs::metadata(path)?)?;
    if fs::read_to_string(path)? != expected {
        return Err(invalid("nonce content does not match the reservation"));
    }
    fs::remove_file(path)
}

#[cfg(unix)]
fn mint_reservation(
    file: &mut File,
    pid_file: &Path,
    backend: &str,
    generation: &BigInt,
) -> io::Result<ServiceReservation> {
    let mut bytes = [0_u8; 16];
    OsRng.try_fill_bytes(&mut bytes).map_err(io::Error::other)?;
    let nonce = hex(&bytes);
    let nonce_path = suffixed(pid_file, ".service-nonce");
    let path = nonce_path
        .to_str()
        .ok_or_else(|| invalid("nonce path is not UTF-8"))?;
    let issued_at = now();
    let payload = json!({"backend":backend,"nonce":nonce,"nonce_path":path,
        "issued_at":issued_at,"boot_id":current_boot_id(),"age_bound_seconds":AGE_BOUND});
    write_record(
        file,
        &role_record("transitioning", generation, Value::Null)?,
    )?;
    create_nonce(&nonce_path, &nonce)?;
    let mut record = role_record("reservation", generation, Value::Null)?;
    record.insert(
        "role".into(),
        to_raw_value(&Value::Null).map_err(io::Error::other)?,
    );
    record.insert(
        "reservation".into(),
        to_raw_value(&payload).map_err(io::Error::other)?,
    );
    if let Err(error) = write_record(file, &record) {
        unlink_matching_nonce(&nonce_path, &nonce);
        return Err(error);
    }
    Ok(ServiceReservation {
        backend: backend.into(),
        nonce,
        nonce_path,
        issued_at,
        boot_id: current_boot_id().into(),
    })
}

#[cfg(unix)]
pub fn reserve_service_start(pid_file: &Path, backend: &str) -> io::Result<ServiceReservation> {
    let mut file = open_lock(pid_file)?;
    if !try_lock(&file)? {
        return Err(invalid("singleton lock is held"));
    }
    let record = clear_stale(stop_hold::read_startable(&mut file)?);
    if reservation_is_live(reservation(&record).as_ref(), now(), current_boot_id()) {
        return Err(invalid("a service start reservation is already live"));
    }
    if other_pid_alive(pid_file) {
        return Err(invalid("a live process still owns the pid file"));
    }
    acquire_record(&mut file, |file| {
        mint_reservation(file, pid_file, backend, &next_generation(&record))
    })
}

/// Explicit input keeps tests and async callers from mutating process-global env.
#[cfg(unix)]
pub fn convert_or_acquire_service_claim(
    pid_file: &Path,
    nonce_path: Option<&Path>,
) -> io::Result<PidFileClaim> {
    let mut file = open_lock(pid_file)?;
    if !try_lock(&file)? {
        return Err(invalid("singleton lock is held"));
    }
    let record = clear_stale(stop_hold::read_startable(&mut file)?);
    let payload = reservation(&record);
    let live = reservation_is_live(payload.as_ref(), now(), current_boot_id());
    let ack = if live {
        let payload = payload.ok_or_else(|| invalid("live reservation is malformed"))?;
        let expected_path = payload["nonce_path"]
            .as_str()
            .ok_or_else(|| invalid("missing nonce path"))?;
        let path = nonce_path
            .filter(|p| *p == Path::new(expected_path))
            .ok_or_else(|| invalid("service nonce path does not match reservation"))?;
        let expected = payload["nonce"]
            .as_str()
            .ok_or_else(|| invalid("missing nonce"))?;
        consume_nonce(path, expected)?;
        json!({"status":"converted","pid":std::process::id(),"nonce":expected})
    } else {
        if nonce_path.is_some_and(Path::is_file) {
            return Err(invalid("service nonce replay refused"));
        }
        Value::Null
    };
    let generation = next_generation(&record);
    acquire_record(&mut file, |file| {
        write_role(file, Role::Daemon, &generation, ack)?;
        write_pid(pid_file)?;
        Ok(())
    })?;
    Ok(PidFileClaim {
        file: Some(file),
        pid_file: pid_file.into(),
        role: Role::Daemon,
        generation,
    })
}

/// Python's marked-service branch selects conversion only for the exact value 1.
#[cfg(unix)]
pub fn claim_from_environment(pid_file: &Path) -> io::Result<Option<PidFileClaim>> {
    if std::env::var(SERVICE_LAUNCH_ENV).as_deref() == Ok("1") {
        let nonce = std::env::var_os(SERVICE_NONCE_ENV)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        convert_or_acquire_service_claim(pid_file, nonce.as_deref()).map(Some)
    } else {
        claim_pid_file(pid_file, Role::Daemon)
    }
}

#[cfg(unix)]
pub fn cancel_service_reservation(pid_file: &Path) -> io::Result<ProbeState> {
    let mut file = open_lock(pid_file)?;
    if !try_lock(&file)? {
        return probe_daemon_lock(pid_file);
    }
    let record = read_record(&mut file)?;
    if stop_hold::refuses_start(&file, record.as_ref())? {
        return Ok(ProbeState::Transitioning);
    }
    if let Some(payload) = reservation(&record)
        && let (Some(path), Some(nonce)) =
            (payload["nonce_path"].as_str(), payload["nonce"].as_str())
    {
        unlink_matching_nonce(Path::new(path), nonce);
    }
    file.set_len(0)?;
    file.sync_all()?;
    Ok(ProbeState::Absent)
}

/// Cancels the caller's reservation if it still owns the singleton record.
/// Returns false if the claim was consumed, replaced, or already removed.
#[cfg(unix)]
pub fn cancel_issued_service_reservation(
    pid_file: &Path,
    issued: &ServiceReservation,
) -> io::Result<bool> {
    let mut lock = match OpenOptions::new()
        .read(true)
        .write(true)
        .open(suffixed(pid_file, ".lock"))
    {
        Ok(file) => LockFile(file),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if !try_lock(&lock)? {
        return Ok(false);
    }
    let record = read_record(&mut lock)?;
    if stop_hold::refuses_start(&lock, record.as_ref())? {
        return Ok(false);
    }
    let Some(current) = reservation(&record) else {
        return Ok(false);
    };
    if current["nonce"].as_str() != Some(issued.nonce.as_str())
        || current["nonce_path"].as_str().map(Path::new) != Some(issued.nonce_path.as_path())
    {
        return Ok(false);
    }
    unlink_matching_nonce(&issued.nonce_path, &issued.nonce);
    lock.set_len(0)?;
    lock.sync_all()?;
    Ok(true)
}
