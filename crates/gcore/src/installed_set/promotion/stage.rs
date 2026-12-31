//! Private staging for managed binary promotion.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use serde::Deserialize;
use serde_json::Value;

use crate::installed_set::{
    OUTPUT_LIMIT, PROBE_TIMEOUT, ProbeError, SET_MEMBERS, capture_probe, exit_code, native_bin_name,
};

#[cfg(not(unix))]
use super::release::file_digest as signed_stage_digest;
#[cfg(unix)]
use super::release::staged_file_digest as signed_stage_digest;
use super::release::{ReleaseIdentity, file_digest, native::probe_native_version};
use super::signing::{CodesignIdentity, sign_with};
use super::trust::trusted_bin_dir;

#[cfg(test)]
mod tests;

/// A candidate and the version established by release preflight.
pub struct StageRequest<'a> {
    pub member: &'a str,
    pub source: &'a Path,
    pub bin_dir: &'a Path,
    pub version: &'a str,
    pub allow_unstamped_ghook: bool,
}

/// A local companion component and its admitted unsigned release identity.
pub struct ComponentStageRequest<'a> {
    pub member: &'a str,
    pub source: &'a Path,
    pub bin_dir: &'a Path,
    pub identity: &'a ReleaseIdentity,
}

/// Owns a private staging directory until the caller swaps or drops the copy.
pub struct StagedCandidate {
    directory: StagingDirectory,
    path: PathBuf,
    runtime_stamp: Option<Vec<u8>>,
    pub(super) member: &'static str,
    pub(super) version: String,
    pub(super) artifact_sha256: String,
    component: Option<ComponentEvidence>,
}

struct ComponentEvidence {
    source_identity: String,
    signed_sha256: String,
}

pub(super) const COMPANION_MEMBERS: [&str; 3] = ["gclient", "gmcp", "gterm"];

impl StagedCandidate {
    pub(super) fn component_release(&self) -> io::Result<ReleaseIdentity> {
        let evidence = self.component.as_ref().ok_or_else(missing_component)?;
        Ok(ReleaseIdentity {
            source_identity: evidence.source_identity.clone(),
            version: self.version.clone(),
            artifact_sha256: self.artifact_sha256.clone(),
        })
    }

    pub(super) fn verify_component_bytes(&self, path: &Path) -> io::Result<()> {
        let evidence = self.component.as_ref().ok_or_else(missing_component)?;
        verify_signed_digest(path, &evidence.signed_sha256)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn runtime_stamp(&self) -> Option<&[u8]> {
        self.runtime_stamp.as_deref()
    }
}

fn missing_component() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "provide a staged companion")
}

pub(super) fn verify_signed_digest(path: &Path, expected: &str) -> io::Result<()> {
    if signed_stage_digest(path)? != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "signed executable differs from its staged sha256",
        ));
    }
    Ok(())
}

impl fmt::Debug for StagedCandidate {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StagedCandidate")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// A kept exec stage is swept once older than this. macOS Gatekeeper scans an exec'd path
/// after the process starts; a path gone before that scan crashed syspolicyd (ENOENT in
/// `staticValidate`). The longest observed lag was seconds, so an hour is a wide margin.
#[cfg(any(unix, windows))]
pub(super) const STAGE_SWEEP_AGE: Duration = Duration::from_secs(60 * 60);

/// Stage directory prefixes this module creates under the bin directory, before the
/// 32-digit lowercase hex suffix.
#[cfg(any(unix, windows))]
fn stage_prefixes() -> impl Iterator<Item = String> {
    SET_MEMBERS
        .into_iter()
        .chain(COMPANION_MEMBERS)
        .map(|member| format!(".{}-staging-", native_bin_name(member)))
        .chain([".gobby-restore-".to_owned()])
}

#[cfg(any(unix, windows))]
fn is_stage_name(name: &str) -> bool {
    stage_prefixes().any(|prefix| {
        name.strip_prefix(&prefix).is_some_and(|suffix| {
            suffix.len() == 32
                && suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
    })
}

/// Remove kept exec stages under `bin_dir` older than [`STAGE_SWEEP_AGE`]: only real
/// directories with a stage name, owned by this user and mode 0700, inspected through the
/// held directory without following links. Returns how many were removed.
#[cfg(unix)]
pub(super) fn sweep_stale_stages(bin_dir: &Path, now: SystemTime) -> io::Result<usize> {
    use rustix::fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags, openat, statat};

    let directory = match openat(
        CWD,
        bin_dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(directory) => directory,
        Err(rustix::io::Errno::NOENT) => return Ok(0),
        Err(error) => return Err(error.into()),
    };
    // SAFETY: geteuid takes no arguments, accesses no caller memory, and cannot fail.
    let owner = unsafe { libc::geteuid() };
    let mut stale = Vec::new();
    for entry in Dir::read_from(&directory)? {
        let entry = entry?;
        let Some(name) = entry
            .file_name()
            .to_str()
            .ok()
            .filter(|name| is_stage_name(name))
        else {
            continue;
        };
        let stat = statat(&directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let modified =
            SystemTime::UNIX_EPOCH + Duration::from_secs(u64::try_from(stat.st_mtime).unwrap_or(0));
        let old = now
            .duration_since(modified)
            .is_ok_and(|age| age > STAGE_SWEEP_AGE);
        if FileType::from_raw_mode(stat.st_mode) == FileType::Directory
            && stat.st_uid == owner
            && Mode::from_raw_mode(stat.st_mode) & (Mode::RWXU | Mode::RWXG | Mode::RWXO)
                == Mode::RWXU
            && old
        {
            stale.push(bin_dir.join(name));
        }
    }
    // std's remove_dir_all removes a symbolic link itself and never follows one inside.
    Ok(remove_stages(stale, |path| fs::remove_dir_all(path)))
}

/// Remove kept exec stages under `bin_dir` older than [`STAGE_SWEEP_AGE`]: only real
/// directories with a stage name that carry the owner-only descriptor
/// [`StagingDirectory::create`] sets, inspected through the held directory without following
/// links, and removed through the inspected handle. An entry whose descriptor this user may not
/// read, or that another process holds, is kept. Returns how many were removed.
#[cfg(windows)]
pub(super) fn sweep_stale_stages(bin_dir: &Path, now: SystemTime) -> io::Result<usize> {
    use std::fs::{File, Metadata};
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};

    use windows_sys::Wdk::Storage::FileSystem::FILE_OPEN;
    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_TRAVERSE,
        READ_CONTROL, SYNCHRONIZE,
    };

    use crate::files_home::windows::nt::{self, SHARE_ALL};
    use crate::windows_security::verify_owner_only;

    let real_directory = |metadata: &Metadata| {
        metadata.is_dir() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
    };
    let directory = match OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(bin_dir)
    {
        Ok(directory) => directory,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    if !real_directory(&directory.metadata()?) {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    let mut stale = Vec::new();
    for entry in fs::read_dir(bin_dir)? {
        let name = entry?.file_name();
        if !name.to_str().is_some_and(is_stage_name) {
            continue;
        }
        let owned = nt::open_at(
            &directory,
            &nt::entry_name(&name)?,
            READ_CONTROL | DELETE,
            SHARE_ALL,
            FILE_OPEN,
            0,
        )
        .and_then(|stage| verify_owner_only(&stage).map(|()| File::from(stage)));
        let stage = match owned {
            Ok(stage) => stage,
            Err(error)
                if error.kind() == io::ErrorKind::PermissionDenied
                    || error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        let metadata = stage.metadata()?;
        let old = now
            .duration_since(metadata.modified()?)
            .is_ok_and(|age| age > STAGE_SWEEP_AGE);
        if real_directory(&metadata) && old {
            stale.push(stage);
        }
    }
    Ok(remove_stages(stale, nt::delete_tree))
}

#[cfg(not(any(unix, windows)))]
pub(super) fn sweep_stale_stages(_bin_dir: &Path, _now: SystemTime) -> io::Result<usize> {
    Ok(0)
}

/// Remove the listed stages and return how many went. Runs after the listing: removing
/// entries mid-listing can make it skip others.
#[cfg(any(unix, windows))]
fn remove_stages<T>(stale: Vec<T>, remove: impl Fn(&T) -> io::Result<()>) -> usize {
    let mut removed = 0;
    for stage in stale {
        match remove(&stage) {
            Ok(()) => removed += 1,
            Err(error) => tracing::warn!(
                error_kind = ?error.kind(),
                "could not sweep binary staging directory"
            ),
        }
    }
    removed
}

/// Sweep before staging; a sweep failure never blocks the promotion.
pub(super) fn sweep_before_staging(bin_dir: &Path) {
    if let Err(error) = sweep_stale_stages(bin_dir, SystemTime::now()) {
        tracing::warn!(
            error_kind = ?error.kind(),
            "could not sweep binary staging directories"
        );
    }
}

pub(super) struct StagingDirectory {
    path: PathBuf,
    kept: bool,
}

impl StagingDirectory {
    /// Creates the directory private to this user: mode 0700 on Unix, the owner-only
    /// descriptor naming this user as owner on Windows.
    #[cfg(not(windows))]
    pub(super) fn create(parent: &Path, prefix: &str) -> io::Result<Self> {
        let path = parent.join(format!(".{prefix}-{}", uuid::Uuid::new_v4().simple()));
        let create = fs::DirBuilder::new();
        #[cfg(unix)]
        let create = {
            use std::os::unix::fs::DirBuilderExt as _;
            let mut create = create;
            create.mode(0o700);
            create
        };
        create.create(&path)?;
        Ok(Self { path, kept: false })
    }

    #[cfg(windows)]
    pub(super) fn create(parent: &Path, prefix: &str) -> io::Result<Self> {
        use windows_sys::Wdk::Storage::FileSystem::{FILE_CREATE, FILE_DIRECTORY_FILE};
        use windows_sys::Win32::Storage::FileSystem::READ_CONTROL;

        use crate::files_home::windows::nt::{self, SHARE_ALL};
        use crate::windows_security::{
            OwnerOnlySecurity, ParentAccess, open_parent, verify_owner_only,
        };

        let name = format!(".{prefix}-{}", uuid::Uuid::new_v4().simple());
        let created = nt::open_at_with_security(
            &open_parent(parent, ParentAccess::Create)?,
            &nt::entry_name(name.as_ref())?,
            READ_CONTROL,
            SHARE_ALL,
            FILE_CREATE,
            FILE_DIRECTORY_FILE,
            Some(&OwnerOnlySecurity::for_process_user()?),
        )?;
        // Built before the check, so a refused directory is removed on return.
        let staging = Self {
            path: parent.join(name),
            kept: false,
        };
        verify_owner_only(&created)?;
        Ok(staging)
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Keep the directory past drop. Call it before anything in it is exec'd, so a deferred
    /// exec scan still finds the path; [`sweep_stale_stages`] removes it later.
    pub(super) fn keep_for_exec_scan(&mut self) {
        self.kept = true;
    }
}

impl Drop for StagingDirectory {
    fn drop(&mut self) {
        if self.kept {
            return;
        }
        if let Err(error) = fs::remove_dir_all(&self.path)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(
                error_kind = ?error.kind(),
                "could not clean up binary staging directory"
            );
        }
    }
}

/// Copy and sign the candidate, then capture ghook's stamp and prepare the copy.
///
/// This runs subprocesses before the generation lock and prepares a copy under
/// the destination directory. The caller owns release admission and the swap.
/// `identity` signs the copy; `None` signs it ad hoc.
pub fn stage_candidate(
    request: StageRequest<'_>,
    identity: Option<&CodesignIdentity>,
    prepare: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<StagedCandidate, String> {
    stage_with(
        request,
        |path| sign(path, identity),
        probe_runtime_stamp,
        prepare,
    )
}

/// Prepare one companion component in an owning private directory, signed with `identity`.
pub fn stage_component_candidate(
    request: ComponentStageRequest<'_>,
    identity: Option<&CodesignIdentity>,
) -> Result<StagedCandidate, String> {
    stage_component_with(request, |path| sign(path, identity), probe_native_version)
}

pub(super) fn stage_component_with(
    request: ComponentStageRequest<'_>,
    sign: impl FnOnce(&Path) -> Result<(), String>,
    probe_version: impl FnOnce(&Path) -> Option<String>,
) -> Result<StagedCandidate, String> {
    let member = COMPANION_MEMBERS
        .into_iter()
        .find(|member| *member == request.member)
        .ok_or_else(|| format!("unknown companion component: {}", request.member))?;
    let identity = request.identity;
    let bin_dir = trusted_bin_dir(request.bin_dir).map_err(|error| format!("{member}: {error}"))?;
    let mut staged = copy_candidate(member, request.source, &bin_dir, &identity.version)?;
    if staged.artifact_sha256 != identity.artifact_sha256 {
        return Err(format!(
            "{member}: staged executable differs from its admitted sha256"
        ));
    }

    if identity.source_identity.trim().is_empty() {
        return Err(format!("{member}: missing trusted source identity"));
    }
    sign(staged.path())?;
    let signed_sha256 = signed_stage_digest(staged.path())
        .map_err(|error| format!("{member}: cannot hash signed executable: {error}"))?;
    staged.directory.keep_for_exec_scan();
    let observed = probe_version(staged.path());
    if observed.as_deref() != Some(identity.version.as_str()) {
        return Err(format!(
            "{member}: staged executable reports version {}, expected {}",
            observed.as_deref().unwrap_or("unavailable"),
            identity.version,
        ));
    }
    verify_signed_digest(staged.path(), &signed_sha256)
        .map_err(|error| format!("{member}: {error}"))?;
    staged.component = Some(ComponentEvidence {
        source_identity: identity.source_identity.clone(),
        signed_sha256,
    });
    Ok(staged)
}

pub(super) fn stage_with(
    request: StageRequest<'_>,
    sign: impl FnOnce(&Path) -> Result<(), String>,
    probe_stamp: impl FnOnce(&Path) -> Result<(i32, Vec<u8>), String>,
    prepare: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<StagedCandidate, String> {
    let member = SET_MEMBERS
        .into_iter()
        .find(|member| *member == request.member)
        .ok_or_else(|| format!("unknown workspace binary set member: {}", request.member))?;
    let bin_dir = trusted_bin_dir(request.bin_dir).map_err(|error| format!("{member}: {error}"))?;
    let mut staged = copy_candidate(member, request.source, &bin_dir, request.version)?;
    sign(staged.path())?;
    if member == "ghook" {
        staged.directory.keep_for_exec_scan();
        let (code, payload) = probe_stamp(staged.path())?;
        staged.runtime_stamp = validate_stamp(
            code,
            payload,
            request.version,
            request.allow_unstamped_ghook,
        )?;
    }
    prepare(staged.path())?;
    Ok(staged)
}

fn copy_candidate(
    member: &'static str,
    source: &Path,
    bin_dir: &Path,
    version: &str,
) -> Result<StagedCandidate, String> {
    let staged_io = |error| format!("{member} binary staging failed: {error}");
    let name = native_bin_name(member);
    sweep_before_staging(bin_dir);
    let directory =
        StagingDirectory::create(bin_dir, &format!("{name}-staging")).map_err(staged_io)?;
    let path = directory.path().join(name);
    copy_executable(source, &path).map_err(staged_io)?;
    let artifact_sha256 = file_digest(&path).map_err(staged_io)?;

    Ok(StagedCandidate {
        path,
        directory,
        runtime_stamp: None,
        member,
        version: version.to_owned(),
        artifact_sha256,
        component: None,
    })
}

fn copy_executable(source: &Path, destination: &Path) -> io::Result<()> {
    if !source.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "candidate is not a regular file",
        ));
    }
    let mut source_options = OpenOptions::new();
    source_options.read(true);
    let mut staging_options = OpenOptions::new();
    staging_options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        source_options.custom_flags(libc::O_NONBLOCK);
        staging_options.mode(0o755);
    }
    let mut input = source_options.open(source)?;
    if !input.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "candidate is not a regular file",
        ));
    }
    let mut output = staging_options.open(destination)?;
    io::copy(&mut input, &mut output)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Set the final mode through the exclusive handle, inside the private directory.
        output.set_permissions(fs::Permissions::from_mode(0o755))?;
    }
    output.sync_all()
}

/// Sign a staged copy on macOS; elsewhere nothing is signed.
fn sign(path: &Path, identity: Option<&CodesignIdentity>) -> Result<(), String> {
    if !cfg!(target_os = "macos") {
        return Ok(());
    }
    sign_with(path, identity, |command| {
        capture_probe(command, Duration::from_secs(30))
    })
}

fn probe_runtime_stamp(path: &Path) -> Result<(i32, Vec<u8>), String> {
    let mut command = Command::new(path);
    command.arg("--runtime-stamp");
    let output = capture_probe(command, PROBE_TIMEOUT).map_err(|error| match error {
        ProbeError::Launch(error) => format!("failed to launch ghook --runtime-stamp: {error}"),
        ProbeError::Wait(error) => format!("ghook --runtime-stamp wait failed: {error}"),
        ProbeError::TimedOut | ProbeError::OutputTimedOut => format!(
            "ghook --runtime-stamp timed out after {} seconds",
            PROBE_TIMEOUT.as_secs()
        ),
    })?;
    Ok((exit_code(output.status), output.stdout))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeStamp {
    ghook_version: String,
    #[serde(rename = "schema_version")]
    _schema_version: Value,
    #[serde(rename = "response_capability")]
    _response_capability: Value,
}

fn validate_stamp(
    code: i32,
    payload: Vec<u8>,
    version: &str,
    allow_unstamped: bool,
) -> Result<Option<Vec<u8>>, String> {
    // Capture could have truncated the stamp, including otherwise valid trailing whitespace.
    if payload.len() >= OUTPUT_LIMIT {
        return Err("ghook --runtime-stamp reached the output limit".into());
    }
    // Serde also accepts positional arrays for structs; a runtime stamp must be an object.
    let is_object = payload.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'{');
    let stamp = (code == 0 && is_object)
        .then(|| serde_json::from_slice::<RuntimeStamp>(&payload).ok())
        .flatten();
    let Some(stamp) = stamp else {
        if allow_unstamped {
            return Ok(None);
        }
        return Err(format!(
            "ghook does not support --runtime-stamp (exit {code}); rebuild ghook from this workspace"
        ));
    };
    let reported = stamp.ghook_version;
    if reported != version
        && !reported
            .strip_prefix(version)
            .is_some_and(|suffix| suffix.starts_with(['-', '+']))
    {
        return Err(format!(
            "ghook --runtime-stamp reports {}, but the candidate reports {}",
            reported.escape_debug(),
            version.escape_debug()
        ));
    }
    Ok(Some(payload))
}

pub(super) fn stage_bundle_member(
    member: &'static str,
    source: &Path,
    bin_dir: &Path,
    version: &str,
    digest: &str,
) -> Result<(StagedCandidate, String), String> {
    let mut staged = copy_candidate(member, source, bin_dir, version)?;
    if staged.artifact_sha256 != digest {
        return Err(format!(
            "{member}: staged executable differs from the signed SHA-256 digest"
        ));
    }
    sign(staged.path(), None)?;
    let signed_digest = signed_stage_digest(staged.path())
        .map_err(|error| format!("{member}: cannot hash signed executable: {error}"))?;
    if SET_MEMBERS.contains(&member) {
        staged.directory.keep_for_exec_scan();
    }
    Ok((staged, signed_digest))
}
