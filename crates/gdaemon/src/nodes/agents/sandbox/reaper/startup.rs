//! Select stale node-owned roots for the existing per-run reap and diagnostic retention.

use super::{
    RUN_TMP_REGISTRATION, SandboxReap, SandboxReaper, StartupAdmission, copy_startup_diagnostic,
    current_uid, grace, managed_execution_root,
};
use gobby_core::held_directory;
use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, Stat, fstat, mkdirat, openat, renameat, statat, unlinkat,
};
use rustix::io::Errno;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
#[cfg(target_os = "macos")]
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use uuid::Uuid;

mod tree;

#[cfg(test)]
mod tests;

/// Startup work bounds resolved once from the node's machine settings.
#[derive(Clone, Copy, Debug)]
pub struct StartupReapLimits {
    pub entries: usize,
    pub artifact_bytes: u64,
}

impl StartupReapLimits {
    pub fn from_settings(settings: &BTreeMap<String, String>) -> Self {
        let bounded = |key: &str, max: u64, default| {
            settings
                .get(key)
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|value| (1..=max).contains(value))
                .unwrap_or(default)
        };
        Self {
            entries: bounded("agent_sandbox.startup_reap_entry_limit", 100_000, 25_000) as usize,
            artifact_bytes: bounded(
                "agent_sandbox.startup_reap_artifact_bytes",
                67_108_864,
                16_777_216,
            ),
        }
    }
}

impl SandboxReaper {
    /// Reap old root directories left by runs absent from the recovered node ledger.
    /// The node caller must own startup, settle its predecessor, and hold launches until this returns.
    pub fn reap_node_startup_roots(
        &self,
        owned_runs: &BTreeSet<Uuid>,
        now: SystemTime,
        minimum_age: Duration,
        limits: StartupReapLimits,
        owns_startup: impl Fn() -> bool,
    ) -> io::Result<BTreeMap<Uuid, SandboxReap>> {
        if !owns_startup() {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "node sandbox startup ownership is unavailable",
            ));
        }
        let Some(cutoff) = now.checked_sub(minimum_age) else {
            return Ok(BTreeMap::new());
        };
        let home = owned_directory(held_directory::open(&self.gobby_home)?)?;
        let managed = managed_execution_root(&self.gobby_home);
        let parents = [
            (
                self.gobby_home.join("run/sandbox"),
                open_parent(&home, "run", "sandbox")?,
            ),
            (
                managed,
                open_parent(&home, "runtime", "managed-executions")?,
            ),
        ];
        let mut grouped = BTreeMap::new();
        let mut scanned = 0;
        let mut scan_failures = 0;
        let mut scan_truncated = false;
        for (path, directory) in &parents {
            let Some(directory) = directory else { continue };
            let iterator = Dir::read_from(directory)?;
            for entry in iterator {
                let entry = entry?;
                let name = entry.file_name().to_bytes();
                if matches!(name, b"." | b"..") {
                    continue;
                }
                if scanned == limits.entries {
                    scan_truncated = true;
                    break;
                }
                scanned += 1;
                let Ok(text) = std::str::from_utf8(name) else {
                    continue;
                };
                let Ok(run) = Uuid::parse_str(text) else {
                    continue;
                };
                if owned_runs.contains(&run) || run.to_string() != text {
                    continue;
                }
                match RootCandidate::open(directory, path, text, cutoff) {
                    Ok(Some(candidate)) => {
                        grouped.entry(run).or_insert_with(Vec::new).push(candidate)
                    }
                    Ok(None) => (),
                    Err(error) => {
                        scan_failures += 1;
                        tracing::debug!(target: "gobby.nodes.agents.sandbox", %error, %run, "Could not admit sandbox root");
                    }
                }
            }
        }
        let mut remaining_entries = limits.entries;
        let mut remaining_artifact_bytes = limits.artifact_bytes;
        let mut reaps = BTreeMap::new();
        let retention = (!grouped.is_empty())
            .then(|| {
                let logs = create_owned_child(&home, "logs")?;
                create_owned_child(&logs, "sandbox-violations")
            })
            .transpose()?;
        for (run, candidates) in grouped {
            let Some(retention) = retention.as_ref() else {
                break;
            };
            if !owns_startup() {
                tracing::warn!(target: "gobby.nodes.agents.sandbox", "Node startup ownership lost; stopped sandbox sweep");
                break;
            }
            let admit = |path: &Path| {
                owns_startup()
                    && held_directory::still_names(&self.gobby_home, &home)
                    && held_directory::still_names(&self.retention_root(), retention)
                    && candidates
                        .iter()
                        .any(|entry| entry.path == path && entry.still_eligible())
            };
            let roots: Vec<_> = candidates.iter().map(|entry| entry.path.clone()).collect();
            let run_id = run.to_string();
            if roots.iter().any(|path| admit(path))
                && let Err(error) = self
                    .retain_monitor_backlog_bounded(&run_id, Some(&mut remaining_artifact_bytes))
            {
                tracing::warn!(target: "gobby.nodes.agents.sandbox", %error, %run, "Could not retain startup sandbox monitor backlog");
            }
            let reap = self.reap_admitted_roots(
                &run_id,
                &roots,
                Some(StartupAdmission {
                    is_current: &admit,
                    roots: &candidates,
                    owns_startup: &owns_startup,
                    retention,
                    remaining_artifact_bytes: &mut remaining_artifact_bytes,
                    remaining_entries: &mut remaining_entries,
                }),
            );
            reaps.insert(run, reap);
        }
        let skipped: usize = reaps.values().map(|reap| reap.skipped_roots).sum();
        tracing::info!(target: "gobby.nodes.agents.sandbox", scanned, scan_failures, scan_truncated, skipped, work_entries = limits.entries - remaining_entries, "Finished node sandbox startup sweep");
        Ok(reaps)
    }

    pub(super) fn record_startup_retention(
        &self,
        directory: &File,
        run_id: &str,
        reap: &SandboxReap,
    ) -> io::Result<()> {
        let log_file = reap
            .retained_violation_log
            .as_deref()
            .and_then(Path::file_name)
            .and_then(OsStr::to_str);
        let Some(log_file) = log_file else {
            return Ok(());
        };
        let settings_file = reap
            .retained_settings
            .as_deref()
            .and_then(Path::file_name)
            .and_then(OsStr::to_str);
        let record = json!({ "violation_log": log_file, "settings": settings_file });
        if !held_directory::still_names(&self.retention_root(), directory) {
            return Err(io::Error::other(
                "sandbox diagnostic directory changed before recording retention",
            ));
        }
        let name = format!("{run_id}.retention.json");
        let temporary = format!(".{run_id}.{}.record", Uuid::new_v4());
        let bytes = serde_json::to_vec(&record)?;
        directory.sync_all()?;
        write_new(directory, &temporary, |file| file.write_all(&bytes))?;
        if let Err(error) = renameat(directory, temporary.as_str(), directory, name.as_str()) {
            discard(directory, &temporary);
            return Err(error.into());
        }
        directory.sync_all()
    }
}

pub(super) fn publish_diagnostic(
    directory: &File,
    name: &str,
    input: File,
    budget: &mut u64,
) -> io::Result<()> {
    write_new(directory, name, |file| {
        copy_startup_diagnostic(input, file, budget)
    })
}

fn write_new(
    directory: &File,
    name: &str,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let mut file: File = openat(
        directory,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )?
    .into();
    let result = write(&mut file).and_then(|()| file.sync_all());
    if result.is_err() {
        discard(directory, name);
    }
    result
}

fn discard(directory: &File, name: &str) {
    if let Err(error) = unlinkat(directory, name, AtFlags::empty()) {
        tracing::warn!(%name, %error, "Could not discard unpublished sandbox evidence");
    }
}

pub(super) struct RootCandidate<'a> {
    directory: &'a File,
    path: PathBuf,
    name: String,
    identity: Stat,
    cutoff: SystemTime,
}

impl<'a> RootCandidate<'a> {
    fn open(
        directory: &'a File,
        parent: &Path,
        name: &str,
        cutoff: SystemTime,
    ) -> io::Result<Option<Self>> {
        Ok(
            admitted_stat(directory, name, cutoff)?.map(|identity| Self {
                directory,
                path: parent.join(name),
                name: name.to_owned(),
                identity,
                cutoff,
            }),
        )
    }

    fn still_eligible(&self) -> bool {
        self.path
            .parent()
            .is_some_and(|parent| held_directory::still_names(parent, self.directory))
            && matches!(admitted_stat(self.directory, &self.name, self.cutoff), Ok(Some(stat))
                if stat.st_dev == self.identity.st_dev && stat.st_ino == self.identity.st_ino)
    }

    fn still_names_root(&self) -> bool {
        statat(
            self.directory,
            self.name.as_str(),
            AtFlags::SYMLINK_NOFOLLOW,
        )
        .is_ok_and(|live| tree::same_entry(&self.identity, &live).is_ok())
    }

    fn hold(&self) -> io::Result<File> {
        let root = open_owned_child(self.directory, &self.name)?;
        tree::same_entry(&self.identity, &fstat(&root)?)?;
        Ok(root)
    }
}

fn admitted_stat(directory: &File, name: &str, cutoff: SystemTime) -> io::Result<Option<Stat>> {
    let stat = match statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let modified = u32::try_from(stat.st_mtime_nsec)
        .ok()
        .and_then(|nanos| chrono::DateTime::from_timestamp(stat.st_mtime, nanos))
        .map(SystemTime::from);
    Ok(
        (FileType::from_raw_mode(stat.st_mode) == FileType::Directory
            && stat.st_uid == current_uid()
            && stat.st_mode & 0o022 == 0
            && modified.is_some_and(|modified| modified < cutoff))
        .then_some(stat),
    )
}

pub(super) enum RootReap {
    Removed(u64),
    Retained,
}

pub(super) fn cleanup_root(root: &Path, scope: &mut StartupAdmission<'_>) -> io::Result<RootReap> {
    let candidate = scope
        .roots
        .iter()
        .find(|candidate| candidate.path == root)
        .ok_or_else(|| io::Error::other("sandbox root was not selected"))?;
    let held = candidate.hold()?;
    if !(scope.is_current)(root) {
        return Err(io::Error::other("sandbox root changed before cleanup"));
    }
    let still_owned = || (scope.owns_startup)() && candidate.still_names_root();
    let temporary_bytes =
        remove_registered_tmp(&held, root, &still_owned, scope.remaining_entries)?;
    let mut work = tree::Walk::new(scope.remaining_entries, &still_owned);
    let held = held.into();
    work.check_ownership()?;
    if grace::prune_and_mark_held(&held, |directory, keep| work.prune(directory, keep))? {
        return Ok(RootReap::Retained);
    }
    work.prune(&held, &[])?;
    work.remove_empty_root(candidate.directory, &candidate.name, &candidate.identity)?;
    Ok(RootReap::Removed(
        temporary_bytes.saturating_add(work.removed_bytes),
    ))
}

fn remove_registered_tmp(
    root: &File,
    root_path: &Path,
    still_owned: &dyn Fn() -> bool,
    entries: &mut usize,
) -> io::Result<u64> {
    const REGISTRATION_LIMIT: u64 = 4096;
    let Some(mut registration) = open_artifact(root, RUN_TMP_REGISTRATION)? else {
        return Ok(0);
    };
    let mut contents = String::new();
    (&mut registration)
        .take(REGISTRATION_LIMIT + 1)
        .read_to_string(&mut contents)?;
    let path = Path::new(&contents);
    let parent = fs::canonicalize(std::env::temp_dir())?;
    let name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
    if contents.len() as u64 > REGISTRATION_LIMIT
        || path.parent() != Some(parent.as_path())
        || !name.starts_with("gobby-")
        || name.len() != 14
        || path == root_path
    {
        return Err(io::Error::other("invalid sandbox temp registration"));
    }
    // The system temp parent may be writable to other users. Hold the child and
    // authenticate its ownership and identity before walking it.
    let parent = held_directory::open(&parent)?;
    let temporary = match open_owned_child(&parent, name) {
        Ok(temporary) => temporary,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let identity = fstat(&temporary)?;
    let owns_temporary = || {
        still_owned()
            && statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW)
                .is_ok_and(|live| tree::same_entry(&identity, &live).is_ok())
    };
    let mut work = tree::Walk::new(entries, &owns_temporary);
    work.prune(&temporary, &[])?;
    work.remove_empty_root(&parent, name, &identity)?;
    Ok(work.removed_bytes)
}

fn open_artifact(root: &File, name: &str) -> io::Result<Option<File>> {
    let file: File = match openat(
        root,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(file) => file.into(),
        Err(Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let stat = fstat(&file)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_uid != current_uid()
    {
        return Err(io::Error::other("invalid sandbox artifact"));
    }
    Ok(Some(file))
}

pub(super) fn run_artifact(
    root: &Path,
    relative: &str,
    scope: &StartupAdmission<'_>,
) -> io::Result<Option<File>> {
    let candidate = scope
        .roots
        .iter()
        .find(|candidate| candidate.path == root)
        .ok_or_else(|| io::Error::other("sandbox root was not selected"))?;
    let root = candidate.hold()?;
    let (directory, filename) = relative
        .split_once('/')
        .ok_or_else(|| io::Error::other("invalid sandbox diagnostic path"))?;
    let directory = match open_owned_child(&root, directory) {
        Ok(directory) => directory,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    open_artifact(&directory, filename)
}

fn open_parent(home: &File, namespace: &str, leaf: &str) -> io::Result<Option<File>> {
    match open_owned_child(home, namespace).and_then(|namespace| open_owned_child(&namespace, leaf))
    {
        Ok(directory) => Ok(Some(directory)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn create_owned_child(parent: &File, name: &str) -> io::Result<File> {
    match mkdirat(parent, name, Mode::RWXU) {
        Ok(()) => parent.sync_all()?,
        Err(Errno::EXIST) => (),
        Err(error) => return Err(error.into()),
    }
    open_owned_child(parent, name)
}

fn open_owned_child(parent: &File, name: &str) -> io::Result<File> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    owned_directory(File::from(openat(parent, name, flags, Mode::empty())?))
}

fn owned_directory(directory: File) -> io::Result<File> {
    let metadata = directory.metadata()?;
    if metadata.uid() != current_uid() || metadata.mode() & 0o022 != 0 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "node sandbox directory is not owner-controlled",
        ));
    }
    #[cfg(target_os = "macos")]
    if held_directory::acl_allows_write(directory.as_fd())? {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "node sandbox directory allows mutation by ACL",
        ));
    }
    Ok(directory)
}
