//! Ports `sandbox_reaper.py`'s per-run reap: retain a run's monitor backlog, newest
//! violation log and its settings under `logs/sandbox-violations`, then remove the run's
//! roots under `run/sandbox` and `runtime/managed-executions` without following links.
//! Unlike Python, a root holding exec subtrees is pruned to them and kept for the exec
//! grace (see [`grace`]); each reap removes kept roots past it.

mod grace;
mod startup;
pub use startup::StartupReapLimits;

use std::{
    collections::BTreeMap,
    fs::{self, DirBuilder, File, Metadata, OpenOptions},
    io::{self, ErrorKind, Read},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    os::unix::io::AsRawFd,
    path::{Path, PathBuf},
    time::SystemTime,
};

struct StartupAdmission<'a> {
    is_current: &'a dyn Fn(&Path) -> bool,
    roots: &'a [startup::RootCandidate<'a>],
    owns_startup: &'a dyn Fn() -> bool,
    retention: &'a File,
    remaining_artifact_bytes: &'a mut u64,
    remaining_entries: &'a mut usize,
}

enum Artifact {
    Path(PathBuf),
    Held(File),
}

fn select_artifact(
    root: &Path,
    relative: &str,
    startup: Option<&StartupAdmission<'_>>,
) -> io::Result<Option<(Artifact, Metadata)>> {
    if let Some(scope) = startup {
        return startup::run_artifact(root, relative, scope)?
            .map(|file| {
                let info = file.metadata()?;
                Ok((Artifact::Held(file), info))
            })
            .transpose();
    }
    Ok(run_artifact(root, relative)?.map(|(path, info)| (Artifact::Path(path), info)))
}

use gobby_agents::{release::SandboxRetention, retained_violation_count};
use gobby_core::route_family::BoxFut;

use super::monitor::{LOCK_NAME, current_uid, socket_directory, validate_run_key, violations_dir};
use super::paths::managed_execution_root;
use super::runner_reap::{RunnerWaits, reap_runner_tree};
use super::runtime::{SRT_SETTINGS_RELATIVE_PATH, SRT_VIOLATIONS_RELATIVE_PATH};
use crate::hook_session_end::{
    ReapedSessionEndSandbox, SessionEndSandboxReaping, SessionEndSandboxRequest,
};
use uuid::Uuid;

/// Marks a run root pruned to its exec-holding subtrees; its age starts the exec grace.
pub const EXEC_GRACE_MARKER: &str = ".gobby-exec-grace";

/// Holds the path of a run's short temporary directory, which lies outside the run root.
pub(super) const RUN_TMP_REGISTRATION: &str = "tmp-path";

/// `SandboxReapResult`: what one reap removed, skipped and retained.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SandboxReap {
    pub removed_roots: usize,
    pub removed_bytes: u64,
    pub skipped_roots: usize,
    /// Roots pruned to their exec-holding subtrees and kept for the exec grace.
    pub retained_roots: usize,
    pub first_skipped_path: Option<PathBuf>,
    pub retained_violation_log: Option<PathBuf>,
    pub retained_settings: Option<PathBuf>,
}

/// The daemon's sandbox reaper for one Gobby home.
#[derive(Debug, Clone)]
pub struct SandboxReaper {
    gobby_home: PathBuf,
    socket_directory: PathBuf,
}

impl SandboxReaper {
    /// `env` is the daemon environment, read for the SRT socket directory override as the
    /// monitor reads it.
    pub fn new(gobby_home: PathBuf, env: &BTreeMap<String, String>) -> Self {
        let socket_directory = socket_directory(&gobby_home, env);
        Self {
            gobby_home,
            socket_directory,
        }
    }

    /// `_reap_run_roots`: reaps both roots of `run_id`. A run id that is empty, `.`, `..`
    /// or not a single path component is refused as `InvalidInput`.
    pub fn reap_roots(&self, run_id: &str) -> io::Result<SandboxReap> {
        let single = Path::new(run_id).file_name().and_then(|name| name.to_str()) == Some(run_id);
        if !single || run_id == "." || run_id == ".." {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "invalid sandbox run id",
            ));
        }
        // A backlog that cannot be retained stays for broker recovery, as in Python.
        let _ = self.retain_monitor_backlog(run_id);
        let parents = [
            self.gobby_home.join("run").join("sandbox"),
            managed_execution_root(&self.gobby_home),
        ];
        let roots = parents.clone().map(|parent| parent.join(run_id));
        let mut reap = self.reap_run_roots(run_id, &roots);
        let now = SystemTime::now();
        for parent in &parents {
            let (removed, failed) = grace::remove_expired(parent, now);
            reap.removed_roots += removed;
            // A held-handle removal stops at a directory it may not empty: grant the owner
            // access, still without following links, and remove what the grace kept again.
            for root in failed {
                if remove_kept_with_access(&root) == grace::Marked::Removed {
                    reap.removed_roots += 1;
                }
            }
        }
        Ok(reap)
    }

    fn retention_root(&self) -> PathBuf {
        violations_dir(&self.gobby_home)
    }

    /// `_reap_roots` after the backlog step.
    fn reap_run_roots(&self, run_id: &str, roots: &[PathBuf]) -> SandboxReap {
        self.reap_admitted_roots(run_id, roots, None)
    }

    fn reap_admitted_roots(
        &self,
        run_id: &str,
        roots: &[PathBuf],
        mut startup: Option<StartupAdmission<'_>>,
    ) -> SandboxReap {
        let mut reap = SandboxReap::default();
        let mut to_remove: Vec<&PathBuf> = Vec::new();
        let mut logs: Vec<(Artifact, Metadata, &PathBuf)> = Vec::new();
        for root in roots {
            if startup
                .as_ref()
                .is_some_and(|scope| !(scope.is_current)(root))
            {
                skip(&mut reap, root);
                continue;
            }
            let artifact = if startup.is_some() {
                select_artifact(root, SRT_VIOLATIONS_RELATIVE_PATH, startup.as_ref()).map(Some)
            } else {
                lstat(root).and_then(|found| match found {
                    None => Ok(None),
                    Some(_) => select_artifact(root, SRT_VIOLATIONS_RELATIVE_PATH, None).map(Some),
                })
            };
            match artifact {
                Ok(None) => {}
                Ok(Some(log)) => {
                    to_remove.push(root);
                    if let Some((source, info)) = log {
                        logs.push((source, info, root));
                    }
                }
                Err(_) => skip(&mut reap, root),
            }
        }

        let mut failed_root = None;
        // Python's `max` keeps the first of equal candidates; `max_by_key` keeps the last.
        let newest = logs
            .into_iter()
            .rev()
            .max_by_key(|(_, info, _)| (info.mtime(), info.mtime_nsec()));
        if let Some((source, _, source_root)) = newest {
            // Retention is all or nothing per run: a partial copy would advertise
            // diagnostics the record cannot pair, so a failure keeps the root.
            match self.retain_log_and_settings(run_id, source, source_root, startup.as_mut()) {
                Ok((log, settings)) => {
                    reap.retained_violation_log = Some(log);
                    reap.retained_settings = settings;
                }
                Err(_) => {
                    failed_root = Some(source_root);
                    skip(&mut reap, source_root);
                }
            }
        }

        if let Some(scope) = startup.as_ref()
            && (failed_root.is_some()
                || !to_remove.iter().any(|root| (scope.is_current)(root))
                || self
                    .record_startup_retention(scope.retention, run_id, &reap)
                    .is_err())
        {
            for root in to_remove
                .into_iter()
                .filter(|root| Some(*root) != failed_root)
            {
                skip(&mut reap, root);
            }
            return reap;
        }

        for root in to_remove {
            if Some(root) == failed_root {
                continue;
            }
            if let Some(scope) = startup.as_mut() {
                match startup::cleanup_root(root, scope) {
                    Ok(startup::RootReap::Removed(bytes)) => {
                        reap.removed_roots += 1;
                        reap.removed_bytes = reap.removed_bytes.saturating_add(bytes);
                    }
                    Ok(startup::RootReap::Retained) => reap.retained_roots += 1,
                    Err(error) => {
                        tracing::warn!(%error, root = %root.display(), "Could not clean up admitted sandbox root");
                        skip(&mut reap, root);
                    }
                }
                continue;
            }
            if retain_for_exec_grace(root) {
                reap.retained_roots += 1;
                continue;
            }
            match remove_sized(root) {
                Ok(Some(bytes)) => {
                    reap.removed_roots += 1;
                    reap.removed_bytes += bytes;
                }
                Ok(None) | Err(_) => {
                    if !matches!(lstat(root), Ok(None)) {
                        skip(&mut reap, root);
                    }
                }
            }
        }
        reap
    }

    fn retain_log_and_settings(
        &self,
        run_id: &str,
        source: Artifact,
        source_root: &Path,
        startup: Option<&mut StartupAdmission<'_>>,
    ) -> io::Result<(PathBuf, Option<PathBuf>)> {
        let settings =
            select_artifact(source_root, SRT_SETTINGS_RELATIVE_PATH, startup.as_deref())?;
        let (is_current, mut retention) = startup.map_or((None, None), |scope| {
            (
                Some(scope.is_current),
                Some((scope.retention, &mut *scope.remaining_artifact_bytes)),
            )
        });
        let check = || {
            if is_current.is_some_and(|is_current| !is_current(source_root)) {
                return Err(io::Error::other(
                    "sandbox root changed before diagnostic copy",
                ));
            }
            Ok(())
        };
        check()?;
        let generation = retention
            .as_ref()
            .map(|_| format!("{run_id}.{}", Uuid::new_v4()));
        let stem = generation.as_deref().unwrap_or(run_id);
        let log = self.retain_artifact(
            source,
            run_id,
            &format!("{stem}.jsonl"),
            retention
                .as_mut()
                .map(|(directory, budget)| (*directory, &mut **budget)),
        )?;
        let settings = match settings {
            Some((settings, _)) => {
                let result = check().and_then(|()| {
                    self.retain_artifact(
                        settings,
                        run_id,
                        &format!("{stem}.settings.json"),
                        retention
                            .as_mut()
                            .map(|(directory, budget)| (*directory, &mut **budget)),
                    )
                });
                match result {
                    Ok(path) => Some(path),
                    Err(error) => {
                        if let Some((directory, _)) = retention
                            && let Some(name) = log.file_name()
                            && let Err(cleanup) =
                                rustix::fs::unlinkat(directory, name, rustix::fs::AtFlags::empty())
                        {
                            tracing::warn!(%cleanup, %run_id, "Could not discard unpublished sandbox log");
                        }
                        return Err(error);
                    }
                }
            }
            None => None,
        };
        Ok((log, settings))
    }

    /// `_retain_run_artifact`: copies `source` through a private temporary file renamed
    /// over `<retention>/<filename>`.
    fn retain_artifact(
        &self,
        source: Artifact,
        run_id: &str,
        filename: &str,
        startup: Option<(&File, &mut u64)>,
    ) -> io::Result<PathBuf> {
        let retention = self.retention_root();
        if startup.is_none() {
            make_retention_directory(&retention)?;
        }
        let destination = retention.join(filename);
        // Python follows a link swapped in after its lstat; this open refuses one, and
        // does not block on a FIFO swapped in.
        let mut input = match source {
            Artifact::Path(path) => OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)?,
            Artifact::Held(file) => file,
        };
        if !input.metadata()?.file_type().is_file() {
            return Err(io::Error::other("retained sandbox artifact is not a file"));
        }
        if let Some((directory, budget)) = startup {
            startup::publish_diagnostic(directory, filename, input, budget)?;
            return Ok(destination);
        }
        let mut temporary = tempfile::Builder::new()
            .prefix(&format!(".{run_id}."))
            .tempfile_in(&retention)?;
        io::copy(&mut input, temporary.as_file_mut())?;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        temporary
            .persist(&destination)
            .map_err(|error| error.error)?;
        Ok(destination)
    }

    /// `_retain_monitor_backlog`: appends a run's closed broker snapshot to its retained
    /// backlog under the monitor's lock, then removes the snapshot.
    fn retain_monitor_backlog(&self, run_id: &str) -> io::Result<Option<PathBuf>> {
        self.retain_monitor_backlog_bounded(run_id, None)
    }

    fn retain_monitor_backlog_bounded(
        &self,
        run_id: &str,
        budget: Option<&mut u64>,
    ) -> io::Result<Option<PathBuf>> {
        if validate_run_key(run_id).is_err() {
            return Ok(None);
        }
        let source = self
            .socket_directory
            .join(format!("{run_id}.srt-backlog.jsonl"));
        if lstat(&source)?.is_none() {
            return Ok(None);
        }
        let open_flags = libc::O_NOFOLLOW
            | if budget.is_some() {
                libc::O_NONBLOCK
            } else {
                0
            };
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(open_flags)
            .open(self.socket_directory.join(LOCK_NAME))?;
        owned_regular(&lock.metadata()?, "unsafe monitor recovery lock")?;
        let lock_flags = if budget.is_some() {
            libc::LOCK_EX | libc::LOCK_NB
        } else {
            libc::LOCK_EX
        };
        // SAFETY: `lock` owns a valid descriptor for this call; flock only reads it. The
        // lock is released when `lock` is dropped at the end of this function.
        if unsafe { libc::flock(lock.as_raw_fd(), lock_flags) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let Some(info) = lstat(&source)? else {
            return Ok(None);
        };
        owned_regular(&info, "unsafe monitor backlog")?;
        let destination = self
            .retention_root()
            .join(format!("{run_id}.monitor-backlog.jsonl"));
        make_retention_directory(&self.retention_root())?;
        let mut evidence = OpenOptions::new()
            .read(true)
            .custom_flags(open_flags)
            .open(&source)?;
        owned_regular(&evidence.metadata()?, "unsafe monitor backlog")?;
        let mut retained = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(open_flags)
            .open(&destination)?;
        owned_regular(&retained.metadata()?, "unsafe monitor retention")?;
        retained.set_permissions(fs::Permissions::from_mode(0o600))?;
        if let Some(budget) = budget {
            use std::io::Write;
            let mut bytes = Vec::new();
            copy_startup_diagnostic(evidence, &mut bytes, budget)?;
            retained.write_all(&bytes)?;
            retained.sync_all()?;
        } else {
            io::copy(&mut evidence, &mut retained)?;
        }
        fs::remove_file(&source)?;
        drop(lock);
        Ok(Some(destination))
    }
}

fn copy_startup_diagnostic(
    input: File,
    output: &mut impl io::Write,
    remaining: &mut u64,
) -> io::Result<()> {
    let length = input.metadata()?.len();
    if *remaining == 0 || length > *remaining {
        return Err(io::Error::other(
            "sandbox startup diagnostic budget exhausted",
        ));
    }
    let limit = std::mem::take(remaining);
    let copied = io::copy(&mut input.take(limit.saturating_add(1)), output)?;
    *remaining = limit
        .checked_sub(copied)
        .ok_or_else(|| io::Error::other("sandbox diagnostic exceeded startup copy budget"))?;
    Ok(())
}

impl SandboxReaper {
    /// Reap the terminal run's runner tree and roots. Call from a blocking thread.
    pub(crate) fn reap_terminal_run(
        &self,
        run_id: uuid::Uuid,
    ) -> io::Result<ReapedSessionEndSandbox> {
        let run_id = run_id.to_string();
        reap_runner_tree(&self.gobby_home, &run_id, RunnerWaits::default());
        let reap = self.reap_roots(&run_id)?;
        let text = |path: Option<PathBuf>| path.map(|path| path.to_string_lossy().into_owned());
        let retained = SandboxRetention {
            violation_path: text(reap.retained_violation_log),
            settings_path: text(reap.retained_settings),
        };
        let violations = retained
            .violation_path
            .as_deref()
            .map(|path| retained_violation_count(&self.gobby_home, path));
        Ok(ReapedSessionEndSandbox {
            retained,
            violations,
        })
    }
}

impl SessionEndSandboxReaping for SandboxReaper {
    fn reap(
        &self,
        request: SessionEndSandboxRequest,
    ) -> BoxFut<'_, anyhow::Result<ReapedSessionEndSandbox>> {
        let reaper = self.clone();
        Box::pin(async move {
            Ok(
                tokio::task::spawn_blocking(move || reaper.reap_terminal_run(request.run_id))
                    .await??,
            )
        })
    }
}

fn skip(reap: &mut SandboxReap, root: &Path) {
    reap.skipped_roots += 1;
    reap.first_skipped_path
        .get_or_insert_with(|| root.to_path_buf());
}

/// `_lstat`: `None` for a path that does not exist.
fn lstat(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(info) => Ok(Some(info)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn real_directory(info: Option<&Metadata>) -> bool {
    info.is_some_and(|info| info.file_type().is_dir())
}

fn owned_regular(info: &Metadata, what: &str) -> io::Result<()> {
    if info.file_type().is_file() && info.uid() == current_uid() {
        Ok(())
    } else {
        Err(io::Error::other(what.to_owned()))
    }
}

/// `_run_artifact`: a regular file at `relative` inside a real run root whose parent is
/// a real directory.
fn run_artifact(root: &Path, relative: &str) -> io::Result<Option<(PathBuf, Metadata)>> {
    if !real_directory(lstat(root)?.as_ref()) {
        return Ok(None);
    }
    let source = root.join(relative);
    let Some(parent) = source.parent() else {
        return Ok(None);
    };
    if !real_directory(lstat(parent)?.as_ref()) {
        return Ok(None);
    }
    Ok(lstat(&source)?
        .filter(|info| info.file_type().is_file())
        .map(|info| (source, info)))
}

/// `mkdir(mode=0o700, parents=True, exist_ok=True)`: an existing directory is kept as it
/// is; anything else in its place is an error.
fn make_retention_directory(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    match DirBuilder::new().mode(0o700).create(path) {
        Err(error) if error.kind() == ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
        result => result,
    }
}

/// Run end for a root that holds exec subtrees: remove its registered temporary directory,
/// then prune it to those subtrees and mark it. `false` leaves the root to full removal: no
/// exec subtree, or any failure, so a root is never partly retained.
fn retain_for_exec_grace(root: &Path) -> bool {
    if !real_directory(lstat(root).ok().flatten().as_ref()) {
        return false;
    }
    let tmp_gone = match registered_run_tmp(root) {
        Ok(Some(run_tmp)) => !run_tmp.exists() || remove_root(&run_tmp, false).unwrap_or(false),
        Ok(None) => true,
        Err(_) => false,
    };
    tmp_gone && grace::prune_and_mark(root).unwrap_or(false)
}

/// A new or resumed run whose root was kept for the exec grace lays out over nothing the
/// grace kept: the exec subtrees, then the marker, are removed first without following links,
/// and the root too when nothing else is in it. Launch files written after the mark (a
/// resumed managed run's reissued credential) stay. A root is kept only when it carries a
/// regular marker this user owns, decided as the grace sweep decides it; anything else is
/// left alone. An error, so the layout refuses, while the marker cannot be removed.
pub(super) fn remove_kept_root(root: &Path) -> io::Result<()> {
    match grace::remove_if_marked(root) {
        grace::Marked::Kept | grace::Marked::Removed => return Ok(()),
        grace::Marked::Failed => {}
    }
    if remove_kept_with_access(root) == grace::Marked::Failed {
        Err(io::Error::other(format!(
            "could not remove the run root kept for the exec grace at {}",
            root.display()
        )))
    } else {
        Ok(())
    }
}

/// As in the sweep: a held-handle removal that failed part way is retried once after every
/// directory left under the root gains owner access.
fn remove_kept_with_access(root: &Path) -> grace::Marked {
    grant_owner_access(root);
    grace::remove_if_marked(root)
}

/// The root's size with its registered temporary directory, then its removal: the
/// removed bytes, or `None` when the root could not be removed.
fn remove_sized(root: &Path) -> io::Result<Option<u64>> {
    let mut bytes = tree_size(root)?;
    if real_directory(lstat(root)?.as_ref())
        && let Some(run_tmp) = registered_run_tmp(root)?
    {
        bytes += tree_size(&run_tmp)?;
    }
    Ok(remove_root(root, true)?.then_some(bytes))
}

/// `_root_size`: logical bytes without following links.
fn tree_size(path: &Path) -> io::Result<u64> {
    let Some(info) = lstat(path)? else {
        return Ok(0);
    };
    let mut total = info.len();
    if info.file_type().is_dir() {
        let mut pending = vec![path.to_path_buf()];
        while let Some(directory) = pending.pop() {
            let Ok(entries) = fs::read_dir(&directory) else {
                continue;
            };
            for entry in entries.flatten() {
                // DirEntry metadata does not follow links.
                if let Ok(child) = entry.metadata() {
                    total += child.len();
                    if child.file_type().is_dir() {
                        pending.push(entry.path());
                    }
                }
            }
        }
    }
    Ok(total)
}

/// `registered_run_tmp`: the daemon-owned short temporary directory a run root
/// registers in its `tmp-path` file, validated without following links.
pub(super) fn registered_run_tmp(root: &Path) -> io::Result<Option<PathBuf>> {
    let registration = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join(RUN_TMP_REGISTRATION))
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    owned_regular(&registration.metadata()?, "invalid run temp registration")?;
    let path = PathBuf::from(io::read_to_string(registration)?);
    let parent = fs::canonicalize(std::env::temp_dir())?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if path.parent() != Some(parent.as_path())
        || !name.starts_with("gobby-")
        || name.len() != 14
        || path == root
    {
        return Err(io::Error::other("invalid registered run temp directory"));
    }
    match lstat(&path)? {
        None => Ok(Some(path)),
        Some(info) if info.file_type().is_dir() && info.uid() == current_uid() => Ok(Some(path)),
        Some(_) => Err(io::Error::other("invalid registered run temp directory")),
    }
}

/// `_remove_root`: unlinks a link or file root, else removes the directory tree without
/// following links, granting the owner access inside the root where removal needs it.
/// `true` only when the root is gone.
fn remove_root(path: &Path, remove_registered_tmp: bool) -> io::Result<bool> {
    let Some(info) = lstat(path)? else {
        return Ok(false);
    };
    if !info.file_type().is_dir() {
        return Ok(fs::remove_file(path).is_ok());
    }
    if remove_registered_tmp
        && let Some(run_tmp) = registered_run_tmp(path)?
        && run_tmp.exists()
        && !remove_root(&run_tmp, false)?
    {
        return Ok(false);
    }
    if fs::remove_dir_all(path).is_err() {
        grant_owner_access(path);
        if fs::remove_dir_all(path).is_err() {
            return Ok(false);
        }
    }
    Ok(lstat(path)?.is_none())
}

/// The `onexc` repair: every real directory left under `root`, `root` included, gains
/// owner read, write and search, so the retried removal can list and empty it. Links
/// are neither followed nor changed.
fn grant_owner_access(root: &Path) {
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(Some(info)) = lstat(&directory) else {
            continue;
        };
        if !info.file_type().is_dir() {
            continue;
        }
        chmod_no_follow(&directory, (info.mode() & 0o7777) | 0o700);
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                pending.push(entry.path());
            }
        }
    }
}

fn chmod_no_follow(path: &Path, mode: u32) {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return;
    };
    // Linux mode_t is already u32. Narrower mode types still need the checked conversion.
    #[cfg(not(target_os = "linux"))]
    let Ok(mode) = libc::mode_t::try_from(mode) else {
        return;
    };
    // SAFETY: `path` is a valid NUL-terminated string for the call; AT_SYMLINK_NOFOLLOW
    // keeps a link swapped in after the check from redirecting the change.
    unsafe {
        libc::fchmodat(
            libc::AT_FDCWD,
            path.as_ptr(),
            mode,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::chmod_no_follow;
    use std::fs;
    use std::io;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn chmod_no_follow_refuses_out_of_range_mode() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let directory = temp.path().join("mode-check");
        fs::create_dir(&directory)?;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;

        chmod_no_follow(&directory, (1 << 16) | 0o750);
        assert_eq!(
            fs::metadata(&directory)?.permissions().mode() & 0o7777,
            0o700
        );

        chmod_no_follow(&directory, 0o750);
        assert_eq!(
            fs::metadata(&directory)?.permissions().mode() & 0o7777,
            0o750
        );
        Ok(())
    }
}
