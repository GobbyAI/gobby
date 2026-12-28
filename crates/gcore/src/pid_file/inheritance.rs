//! Verified adoption of a maintenance claim that this process's direct parent handed to it.
//!
//! The private handoff tuple names the held sidecar description, its role and its record
//! generation. Its producer passes the description and the tuple to exactly one direct child,
//! Unix `gdaemon serve`. The child accepts the description only when every proof holds, then
//! publishes itself as the daemon at the next generation, so the same tuple proves nothing to a
//! second presenter. Every refusal comes before any write. Role and generation are provenance
//! checks, not secrets. Every error renders one fixed diagnostic and never a supplied value.

use std::ffi::OsString;
use std::fmt;
use std::path::Path;

use super::PidFileClaim;

/// The inherited sidecar descriptor number.
pub const LOCK_FD_ENV: &str = "GOBBY_SINGLETON_LOCK_FD";
/// The inherited claim's role; only `maintenance` is ever handed over.
pub const LOCK_ROLE_ENV: &str = "GOBBY_SINGLETON_LOCK_ROLE";
/// The inherited claim's record generation, a decimal integer of any width.
pub const LOCK_GENERATION_ENV: &str = "GOBBY_SINGLETON_LOCK_GENERATION";

const REFUSAL: &str = "inherited singleton claim could not be verified";

/// The captured handoff tuple, still unverified. Raw values keep malformed input an error.
pub struct InheritedClaimInput {
    fd: Option<OsString>,
    role: Option<OsString>,
    generation: Option<OsString>,
    service_launch: bool,
}

impl InheritedClaimInput {
    /// Reads and removes the three handoff names, so no log, runtime or child sees them.
    /// Returns `None` only when all three are absent.
    ///
    /// # Safety
    ///
    /// No other thread may read or write the environment during this call: call it in `main`
    /// before logging, any runtime or any subprocess; only the child watchdog dispatch, which
    /// starts no thread when it returns, may run before it.
    pub unsafe fn capture() -> Option<Self> {
        let take = |name: &str| {
            let value = std::env::var_os(name);
            // SAFETY: the caller guarantees that no other thread touches the environment.
            unsafe { std::env::remove_var(name) };
            value
        };
        let fd = take(LOCK_FD_ENV);
        let role = take(LOCK_ROLE_ENV);
        let generation = take(LOCK_GENERATION_ENV);
        if fd.is_none() && role.is_none() && generation.is_none() {
            return None;
        }
        #[cfg(unix)]
        let service_launch = std::env::var_os(super::SERVICE_LAUNCH_ENV).is_some()
            || std::env::var_os(super::SERVICE_NONCE_ENV).is_some();
        #[cfg(not(unix))]
        let service_launch = false;
        Some(Self {
            fd,
            role,
            generation,
            service_launch,
        })
    }
}

/// Why a present handoff tuple was refused. Every variant renders the same fixed text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InheritedClaimError {
    /// A present tuple lacks one of its three names.
    IncompleteProof,
    /// The descriptor, path, lock, record or parent does not prove the handoff.
    InvalidProof,
    /// The tuple arrived beside a service launch or its nonce.
    ConflictingLaunch,
    /// This platform adopts no inherited descriptor.
    UnsupportedPlatform,
    /// The tuple reached a command other than `gdaemon serve`.
    WrongCommand,
    /// Verification passed, but writing the daemon record or `gobby.pid` failed.
    PublicationFailed,
}

impl fmt::Display for InheritedClaimError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(REFUSAL)
    }
}

impl std::error::Error for InheritedClaimError {}

/// Adopts the claim `input` hands over for `pid_file`, or returns `None` when no tuple was
/// present. A refusal leaves the PID file, the sidecar and the parent's lock untouched, except
/// that [`InheritedClaimError::PublicationFailed`] truncates the sidecar as a failed
/// acquisition does. The caller never falls back to a direct claim after an error.
pub fn adopt_inherited_claim(
    pid_file: &Path,
    input: Option<InheritedClaimInput>,
) -> Result<Option<PidFileClaim>, InheritedClaimError> {
    let Some(input) = input else {
        return Ok(None);
    };
    if input.service_launch {
        return Err(InheritedClaimError::ConflictingLaunch);
    }
    let (Some(fd), Some(role), Some(generation)) = (input.fd, input.role, input.generation) else {
        return Err(InheritedClaimError::IncompleteProof);
    };
    #[cfg(unix)]
    {
        unix::adopt(pid_file, &fd, &role, &generation).map(Some)
    }
    #[cfg(not(unix))]
    {
        // No handle lookup: Windows hands no description to a child.
        let _ = (pid_file, fd, role, generation);
        Err(InheritedClaimError::UnsupportedPlatform)
    }
}

#[cfg(unix)]
mod unix {
    use std::ffi::OsStr;
    use std::fs::{self, File, Metadata};
    use std::io::{Read, Seek, SeekFrom};
    use std::mem::ManuallyDrop;
    use std::os::fd::{FromRawFd, RawFd};
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    use num_bigint::{BigInt, Sign};
    use serde_json::{Value, json};

    use super::super::{
        LockFile, PidFileClaim, PidRecord, Role, acquire_record, current_boot_id,
        decimal_generation, decode_record, next_generation, platform, record_value,
        recorded_generation, suffixed, try_lock, write_pid, write_role,
    };
    use super::InheritedClaimError::{self, InvalidProof, PublicationFailed};

    pub(super) fn adopt(
        pid_file: &Path,
        fd: &OsStr,
        role: &OsStr,
        generation: &OsStr,
    ) -> Result<PidFileClaim, InheritedClaimError> {
        let fd = fd
            .to_str()
            .and_then(decimal_generation)
            .and_then(|fd| RawFd::try_from(fd).ok())
            .filter(|fd| *fd > 2)
            .ok_or(InvalidProof)?;
        let generation = generation
            .to_str()
            .and_then(decimal_generation)
            .filter(|generation| generation.sign() == Sign::Plus)
            .ok_or(InvalidProof)?;
        if role != "maintenance" {
            return Err(InvalidProof);
        }
        // SAFETY: fcntl only inspects the descriptor number; a closed number fails with EBADF.
        let access = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if access == -1 || access & libc::O_ACCMODE != libc::O_RDWR {
            return Err(InvalidProof);
        }
        // Borrowed until accepted: a refusal must neither close nor unlock it.
        // SAFETY: fcntl just proved the descriptor open, and ManuallyDrop never closes it.
        let inherited = ManuallyDrop::new(unsafe { File::from_raw_fd(fd) });
        let held = inherited.metadata().map_err(|_| InvalidProof)?;
        // SAFETY: geteuid has no arguments or memory preconditions.
        let effective_uid = unsafe { libc::geteuid() };
        if !held.file_type().is_file() || held.mode() & 0o077 != 0 || held.uid() != effective_uid {
            return Err(InvalidProof);
        }

        let lock_path = suffixed(pid_file, ".lock");
        // A separate, no-create, no-follow description of the canonical sidecar path.
        let mut canonical = platform::open_regular_read(&lock_path).map_err(|_| InvalidProof)?;
        let named = canonical.metadata().map_err(|_| InvalidProof)?;
        if !named.file_type().is_file() || !same_file(&named, &held) {
            return Err(InvalidProof);
        }
        let raw = read_from_start(&mut canonical)?;
        let record = decode_record(&raw).ok_or(InvalidProof)?;
        let parent = std::os::unix::process::parent_id();
        if !names_handoff(&record, parent, &generation) {
            return Err(InvalidProof);
        }

        // The separate description must see the producer's lock, and the inherited one must
        // be that lock. If the separate description acquires, nothing was handed over: closing
        // it on return releases what it took.
        if try_lock(&canonical).map_err(|_| InvalidProof)? {
            return Err(InvalidProof);
        }
        if !try_lock(&inherited).map_err(|_| InvalidProof)? {
            return Err(InvalidProof);
        }
        if std::os::unix::process::parent_id() != parent
            || platform::observe(parent) != platform::ProcessObservation::Live
        {
            return Err(InvalidProof);
        }

        // Seal before any write or startup effect, then take the one owner of the descriptor.
        // SAFETY: the descriptor is open (checked above); F_GETFD/F_SETFD only change its flags.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        // SAFETY: as above.
        if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } == -1
        {
            return Err(InvalidProof);
        }
        // Until publication succeeds this is a plain File: dropping it closes without unlocking.
        let mut file = ManuallyDrop::into_inner(inherited);

        // Under the proven exclusion, the path still names the held file and the record is
        // unchanged.
        let current = fs::symlink_metadata(&lock_path).map_err(|_| InvalidProof)?;
        if !current.file_type().is_file()
            || !same_file(&current, &held)
            || read_from_start(&mut canonical)? != raw
        {
            return Err(InvalidProof);
        }
        drop(canonical);

        let generation = next_generation(&Some(record));
        acquire_record(&mut file, |file| {
            write_role(file, Role::Daemon, &generation, Value::Null)?;
            write_pid(pid_file)
        })
        .map_err(|_| PublicationFailed)?;
        Ok(PidFileClaim {
            file: Some(LockFile(file)),
            pid_file: pid_file.into(),
            role: Role::Daemon,
            generation,
        })
    }

    /// The record names an unreserved maintenance claim of the direct parent, this boot, at
    /// exactly the presented generation.
    fn names_handoff(record: &PidRecord, parent: u32, generation: &BigInt) -> bool {
        let value = |key: &str| record_value(record, key);
        // Init adopts orphans, so a parent of 1 never proves a living producer.
        parent > 1
            && value("state") == Some(json!("maintenance"))
            && value("role") == Some(json!("maintenance"))
            && value("reservation") == Some(Value::Null)
            && value("ack") == Some(Value::Null)
            && value("boot_id") == Some(json!(current_boot_id()))
            && value("pid") == Some(json!(parent))
            && recorded_generation(record).as_ref() == Some(generation)
    }

    fn same_file(left: &Metadata, right: &Metadata) -> bool {
        left.dev() == right.dev() && left.ino() == right.ino()
    }

    fn read_from_start(file: &mut File) -> Result<Vec<u8>, InheritedClaimError> {
        let mut raw = Vec::new();
        file.seek(SeekFrom::Start(0))
            .and_then(|_| file.read_to_end(&mut raw))
            .map_err(|_| InvalidProof)?;
        Ok(raw)
    }
}
