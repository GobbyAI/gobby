//! Select stale node-owned roots for the existing per-run reap and diagnostic retention.

use super::{
    SandboxReap, SandboxReaper, StartupAdmission, current_uid, managed_execution_root,
    registered_run_tmp,
};
use gobby_core::{durable_file::durable_replace, held_directory};
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, Stat, mkdirat, openat, statat};
use rustix::io::Errno;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, ErrorKind};
#[cfg(target_os = "macos")]
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use uuid::Uuid;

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
            if !owns_startup() {
                tracing::warn!(target: "gobby.nodes.agents.sandbox", "Node startup ownership lost; stopped sandbox sweep");
                break;
            }
            let admit = |path: &Path| {
                owns_startup()
                    && held_directory::still_names(&self.gobby_home, &home)
                    && retention.as_ref().is_some_and(|directory| {
                        held_directory::still_names(&self.retention_root(), directory)
                    })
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
        let directory = owned_directory(held_directory::open(&self.retention_root())?)?;
        if !held_directory::still_names(&self.retention_root(), &directory) {
            return Err(io::Error::other(
                "sandbox diagnostic directory changed before recording retention",
            ));
        }
        let name = format!("{run_id}.retention.json");
        durable_replace(
            &self.retention_root().join(name),
            &serde_json::to_vec(&record)?,
            0o600,
        )
    }
}

struct RootCandidate<'a> {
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

pub(super) fn checked_size(root: &Path, scope: &mut StartupAdmission<'_>) -> io::Result<u64> {
    if !(scope.is_current)(root) {
        return Err(io::Error::other("sandbox root changed before sizing"));
    }
    let mut pending = vec![root.to_owned()];
    if let Some(temporary) = registered_run_tmp(root)? {
        pending.push(temporary);
    }
    let mut bytes = 0_u64;
    while let Some(path) = pending.pop() {
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        bytes = bytes.saturating_add(metadata.len());
        if metadata.is_dir() {
            for entry in fs::read_dir(path)? {
                *scope.remaining_entries = scope
                    .remaining_entries
                    .checked_sub(1)
                    .ok_or_else(|| io::Error::other("sandbox startup tree work limit reached"))?;
                pending.push(entry?.path());
            }
        }
    }
    if !(scope.is_current)(root) {
        return Err(io::Error::other("sandbox root changed before reaping"));
    }
    Ok(bytes)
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
