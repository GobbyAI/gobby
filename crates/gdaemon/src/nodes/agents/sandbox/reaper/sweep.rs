//! Ports `_startup_sweep`: the run roots an earlier daemon left behind. This half lists and
//! reaps them; its caller decides per run, under the deployment fence, whether to reap.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use super::super::prewarm::{is_spare, retire_stale_spare};
use super::{SandboxReap, SandboxReaper, grace, lstat, real_directory, remove_kept_with_access};

/// `_MINIMUM_ORPHAN_AGE_SECONDS`: a younger root is never a leftover.
const MINIMUM_AGE: Duration = Duration::from_secs(60 * 60);

/// The leftover roots of one startup, by directory name: a run id, or any other name.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StaleRoots {
    pub by_name: BTreeMap<String, Vec<PathBuf>>,
    pub skipped_roots: usize,
    pub first_skipped_path: Option<PathBuf>,
}

impl StaleRoots {
    fn add(&mut self, root: PathBuf) {
        if let Some(name) = root.file_name() {
            let name = name.to_string_lossy().into_owned();
            self.by_name.entry(name).or_default().push(root);
        }
    }

    fn skip(&mut self, path: &Path) {
        self.skipped_roots += 1;
        self.first_skipped_path
            .get_or_insert_with(|| path.to_path_buf());
    }

    /// Lists the entries of `parent` last changed before `cutoff`, and its spares apart.
    fn list(
        &mut self,
        parent: &Path,
        cutoff: SystemTime,
        spares: &mut Vec<PathBuf>,
    ) -> io::Result<()> {
        if !real_directory(lstat(parent)?.as_ref()) {
            return Ok(());
        }
        for entry in fs::read_dir(parent)? {
            let entry = entry?;
            let root = entry.path();
            if is_spare(&entry.file_name()) {
                spares.push(root);
                continue;
            }
            match lstat(&root).and_then(|info| info.map(|info| info.modified()).transpose()) {
                Ok(Some(modified)) if modified < cutoff => self.add(root),
                Ok(_) => {}
                Err(_) => self.skip(&root),
            }
        }
        Ok(())
    }
}

impl SandboxReaper {
    /// The roots under both parents that are older than an hour and older than `boot`, this
    /// daemon's own start. A live web chat has a root and no run row, so its age is the only
    /// sign that it is not a leftover. A previous daemon's pre-commit spare is moved aside and
    /// listed at any age.
    pub fn stale_roots(&self, boot: SystemTime, now: SystemTime) -> StaleRoots {
        let mut stale = StaleRoots::default();
        let mut spares = Vec::new();
        let cutoff = now
            .checked_sub(MINIMUM_AGE)
            .unwrap_or(SystemTime::UNIX_EPOCH)
            .min(boot);
        for parent in self.root_parents() {
            if stale.list(&parent, cutoff, &mut spares).is_err() {
                stale.skip(&parent);
            }
        }
        for spare in spares {
            match retire_stale_spare(&spare) {
                Ok(Some(retired)) => stale.add(retired),
                Ok(None) => {}
                Err(_) => stale.skip(&spare),
            }
        }
        stale
    }

    /// Reaps the listed `roots` of one `name`, as at a run's end. A monitor backlog stays for
    /// broker recovery, as in Python.
    pub fn reap_stale(&self, name: &str, roots: &[PathBuf]) -> SandboxReap {
        self.reap_run_roots(name, roots)
    }

    /// Removes the roots under both parents whose exec grace has passed.
    pub fn reap_expired(&self, now: SystemTime) -> SandboxReap {
        let mut reap = SandboxReap::default();
        for parent in self.root_parents() {
            let (removed, failed) = grace::remove_expired(&parent, now);
            reap.removed_roots += removed;
            // A held-handle removal stops at a directory it may not empty: grant the owner
            // access, still without following links, and remove what the grace kept again.
            for root in failed {
                if remove_kept_with_access(&root) == grace::Marked::Removed {
                    reap.removed_roots += 1;
                }
            }
        }
        reap
    }
}
