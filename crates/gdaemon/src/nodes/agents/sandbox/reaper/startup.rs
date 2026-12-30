//! Select stale node-owned roots for the existing per-run reap and diagnostic retention.

use super::{SandboxReap, SandboxReaper, current_uid, managed_execution_root};
use gobby_core::held_directory;
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, openat, statat};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, ErrorKind};
#[cfg(target_os = "macos")]
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use uuid::Uuid;

#[cfg(test)]
mod tests;

impl SandboxReaper {
    /// Reap old root directories left by runs absent from the recovered node ledger.
    /// The node caller must hold startup ownership and finish scanning before it admits launches.
    pub fn reap_node_startup_roots(
        &self,
        owned_runs: &BTreeSet<Uuid>,
        now: SystemTime,
        minimum_age: Duration,
    ) -> io::Result<BTreeMap<Uuid, SandboxReap>> {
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
        let mut grouped: BTreeMap<Uuid, Vec<PathBuf>> = BTreeMap::new();
        for (path, directory) in &parents {
            let Some(directory) = directory else { continue };
            collect_stale(directory, path, owned_runs, cutoff, &mut grouped)?;
        }
        let mut reaps = BTreeMap::new();
        for (run, roots) in grouped {
            // The shared per-run reaper accepts paths. Verify their names still identify
            // the same owner-controlled parents before handing each group to it.
            if !held_directory::still_names(&self.gobby_home, &home)
                || parents.iter().any(|(path, directory)| {
                    directory
                        .as_ref()
                        .is_some_and(|fd| !held_directory::still_names(path, fd))
                })
            {
                tracing::warn!(target: "gobby.nodes.agents.sandbox", "Node sandbox parent changed; stopped the startup sweep");
                break;
            }
            let run_id = run.to_string();
            let _ = self.retain_monitor_backlog(&run_id);
            let reap = self.reap_run_roots(&run_id, &roots);
            reaps.insert(run, reap);
        }
        Ok(reaps)
    }
}

fn collect_stale(
    directory: &File,
    path: &Path,
    owned_runs: &BTreeSet<Uuid>,
    cutoff: SystemTime,
    grouped: &mut BTreeMap<Uuid, Vec<PathBuf>>,
) -> io::Result<()> {
    for entry in Dir::read_from(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Ok(text) = name.to_str() else { continue };
        let Ok(run) = Uuid::parse_str(text) else {
            continue;
        };
        if owned_runs.contains(&run) || run.to_string() != text {
            continue;
        }
        let stat = match statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(rustix::io::Errno::NOENT) => continue,
            Err(error) => return Err(error.into()),
        };
        if FileType::from_raw_mode(stat.st_mode) != FileType::Directory
            || stat.st_uid != current_uid()
            || stat.st_mode & 0o022 != 0
        {
            continue;
        }
        let modified = u32::try_from(stat.st_mtime_nsec)
            .ok()
            .and_then(|nanos| chrono::DateTime::from_timestamp(stat.st_mtime, nanos))
            .map(SystemTime::from);
        if modified.is_some_and(|modified| modified < cutoff) {
            grouped.entry(run).or_default().push(path.join(text));
        }
    }
    Ok(())
}

fn open_parent(home: &File, namespace: &str, leaf: &str) -> io::Result<Option<File>> {
    let open = |parent: &File, name: &str| -> io::Result<File> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        owned_directory(File::from(openat(parent, name, flags, Mode::empty())?))
    };
    match open(home, namespace).and_then(|namespace| open(&namespace, leaf)) {
        Ok(directory) => Ok(Some(directory)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn owned_directory(directory: File) -> io::Result<File> {
    let metadata = directory.metadata()?;
    if metadata.uid() != current_uid() || metadata.mode() & 0o022 != 0 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "node sandbox parent is not owner-controlled",
        ));
    }
    #[cfg(target_os = "macos")]
    if held_directory::acl_allows_write(directory.as_fd())? {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "node sandbox parent allows mutation by ACL",
        ));
    }
    Ok(directory)
}
