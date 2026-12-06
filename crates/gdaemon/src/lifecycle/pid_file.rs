//! Unix singleton protocol shared with Python's offline exclusion tooling.
//!
//! Operations are synchronous, bounded local filesystem work. Lifecycle callers
//! must run them outside async executor threads. A claim owns its flock descriptor;
//! it is never handed to a child. Dropping/releasing preserves the PID record, as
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

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use gobby_core::json::{CANONICAL, Json, dumps};
use num_bigint::BigInt;
use rand::{RngCore, rngs::OsRng};
use serde::Serialize;
use serde_json::value::{RawValue, to_raw_value};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub const SERVICE_LAUNCH_ENV: &str = "GOBBY_SERVICE_LAUNCH";
pub const SERVICE_NONCE_ENV: &str = "GOBBY_SERVICE_NONCE";
/// Lossless JSON fields, including Python integers wider than a machine word.
pub type PidRecord = BTreeMap<String, Box<RawValue>>;
const AGE_BOUND: i64 = 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Daemon,
    Maintenance,
}

impl Role {
    fn name(self) -> &'static str {
        match self {
            Self::Daemon => "daemon",
            Self::Maintenance => "maintenance",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeState {
    Absent,
    Daemon,
    Maintenance,
    LiveReservation,
    StaleReservation,
    Transitioning,
}

/// Immutable projection of a service reservation. Nonces are not diagnostic data.
#[derive(Clone, PartialEq)]
pub struct ServiceReservation {
    pub backend: String,
    pub nonce: String,
    pub nonce_path: PathBuf,
    pub issued_at: f64,
    pub boot_id: String,
}

/// A lock description this process opened itself. Dropping it unlocks the description, then
/// closes it, so the flock ends here even while a child still holds a copy.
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
    pub fn fileno(&self) -> Option<RawFd> {
        self.file.as_ref().map(|file| file.as_raw_fd())
    }

    /// Idempotent. Dropping the owned [`LockFile`] unlocks and closes it.
    pub fn release(&mut self) {
        self.file.take();
    }

    /// Publish a service reservation while still holding exclusion, then release.
    /// On failure the claim remains held; nonce cleanup touches only a minted nonce.
    pub fn into_service_reservation(&mut self, backend: &str) -> io::Result<ServiceReservation> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| invalid("claim is released"))?;
        let record = clear_stale(read_record(file)?);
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
    let regular = |metadata: fs::Metadata| metadata.is_file() && metadata.len() <= PID_RECORD_MAX;
    if !fs::symlink_metadata(pid_file).is_ok_and(regular) {
        return false;
    }
    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(pid_file)
    else {
        return false;
    };
    if !file.metadata().is_ok_and(regular) {
        return false;
    }
    let mut text = String::new();
    file.take(PID_RECORD_MAX + 1)
        .read_to_string(&mut text)
        .is_ok()
        && text.len() as u64 <= PID_RECORD_MAX
        && text.trim().parse::<u32>().ok() == Some(std::process::id())
}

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
    // concurrent threads while another thread launches a process.
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(suffixed(pid_file, ".lock"))
        .map(LockFile)
}

fn try_lock(file: &File) -> io::Result<bool> {
    // SAFETY: the borrowed File keeps the descriptor valid for this syscall.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::WouldBlock {
        Ok(false)
    } else {
        Err(error)
    }
}

fn read_record(file: &mut File) -> io::Result<Option<PidRecord>> {
    file.seek(SeekFrom::Start(0))?;
    let mut raw = Vec::new();
    file.read_to_end(&mut raw)?;
    Ok(decode_record(&raw))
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

fn next_generation(record: &Option<PidRecord>) -> BigInt {
    let generation = record.as_ref().and_then(|r| r.get("generation"));
    let generation = generation
        .and_then(|raw| {
            let text = raw.get().trim();
            if text.starts_with('"') {
                decimal_generation(&serde_json::from_str::<String>(text).ok()?)
            } else {
                decimal_generation(text)
            }
        })
        .unwrap_or_default();
    // Both readers accept only canonical nonnegative ASCII decimal values,
    // without any machine-word bound on the generation or its increment.
    generation + BigInt::from(1)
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
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(pid_file)?;
    file.write_all(std::process::id().to_string().as_bytes())?;
    file.sync_all()
}

fn other_pid_alive(pid_file: &Path) -> bool {
    let Some(pid) = fs::read_to_string(pid_file)
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
    else {
        return false;
    };
    if pid <= 0 || pid as u32 == std::process::id() {
        return false;
    }
    // SAFETY: signal 0 tests existence/permission without delivering a signal.
    unsafe {
        libc::kill(pid, 0) == 0
            || io::Error::last_os_error().kind() == io::ErrorKind::PermissionDenied
    }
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
    let mut file = open_lock(pid_file)?;
    if !try_lock(&file)? {
        return Ok(None);
    }
    let record = clear_stale(read_record(&mut file)?);
    if reservation_is_live(reservation(&record).as_ref(), now(), current_boot_id())
        || other_pid_alive(pid_file)
    {
        return Ok(None);
    }
    let generation = next_generation(&record);
    acquire_record(&mut file, |file| {
        write_role(file, role, &generation, Value::Null)?;
        if role == Role::Daemon {
            write_pid(pid_file)?;
        }
        Ok(())
    })?;
    Ok(Some(PidFileClaim {
        file: Some(file),
        pid_file: pid_file.into(),
        role,
        generation,
    }))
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

fn unlink_matching_nonce(path: &Path, nonce: &str) {
    // Python uses the same owner/mode/content validation as one-shot consume.
    let _ = consume_nonce(path, nonce);
}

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

fn validate_nonce_owner(info: &fs::Metadata) -> io::Result<()> {
    // SAFETY: getuid has no arguments or memory preconditions.
    if info.uid() != unsafe { libc::getuid() } || info.mode() & 0o7777 != 0o600 {
        return Err(invalid("nonce file failed owner/mode validation"));
    }
    Ok(())
}

fn consume_nonce(path: &Path, expected: &str) -> io::Result<()> {
    validate_nonce_owner(&fs::metadata(path)?)?;
    if fs::read_to_string(path)? != expected {
        return Err(invalid("nonce content does not match the reservation"));
    }
    fs::remove_file(path)
}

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

pub fn reserve_service_start(pid_file: &Path, backend: &str) -> io::Result<ServiceReservation> {
    let mut file = open_lock(pid_file)?;
    if !try_lock(&file)? {
        return Err(invalid("singleton lock is held"));
    }
    let record = clear_stale(read_record(&mut file)?);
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
pub fn convert_or_acquire_service_claim(
    pid_file: &Path,
    nonce_path: Option<&Path>,
) -> io::Result<PidFileClaim> {
    let mut file = open_lock(pid_file)?;
    if !try_lock(&file)? {
        return Err(invalid("singleton lock is held"));
    }
    let record = clear_stale(read_record(&mut file)?);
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
        json!({"status":"converted","pid":std::process::id()})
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

pub fn cancel_service_reservation(pid_file: &Path) -> io::Result<ProbeState> {
    let mut file = open_lock(pid_file)?;
    if !try_lock(&file)? {
        return probe_daemon_lock(pid_file);
    }
    if let Some(payload) = reservation(&read_record(&mut file)?)
        && let (Some(path), Some(nonce)) =
            (payload["nonce_path"].as_str(), payload["nonce"].as_str())
    {
        unlink_matching_nonce(Path::new(path), nonce);
    }
    file.set_len(0)?;
    file.sync_all()?;
    Ok(ProbeState::Absent)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `json.dumps(record, sort_keys=True, separators=(",", ":"))` is the checksum
/// contract; the parsed value keeps integer digits as written and floats as floats.
fn canonical(raw: &RawValue) -> io::Result<String> {
    let value = Json::parse(raw.get()).map_err(io::Error::other)?;
    dumps(&value, CANONICAL)
        .map_err(|error| io::Error::other(format!("pid record is not encodable: {error:?}")))
}

pub fn encode_record<T: Serialize + ?Sized>(record: &T) -> io::Result<Vec<u8>> {
    let mut body: PidRecord =
        serde_json::from_str(to_raw_value(record).map_err(io::Error::other)?.get())
            .map_err(io::Error::other)?;
    body.remove("checksum");
    let checksum = hex(&Sha256::digest(
        canonical(&to_raw_value(&body).map_err(io::Error::other)?)?.as_bytes(),
    ));
    body.insert(
        "checksum".into(),
        to_raw_value(&checksum).map_err(io::Error::other)?,
    );
    Ok(canonical(&to_raw_value(&body).map_err(io::Error::other)?)?.into_bytes())
}

pub fn decode_record(raw: &[u8]) -> Option<PidRecord> {
    let mut body: PidRecord = serde_json::from_slice(raw).ok()?;
    let checksum = body.remove("checksum")?;
    let expected = hex(&Sha256::digest(
        canonical(&to_raw_value(&body).ok()?).ok()?.as_bytes(),
    ));
    if serde_json::from_str::<String>(checksum.get()).ok()? != expected {
        return None;
    }
    body.insert("checksum".into(), checksum);
    Some(body)
}
