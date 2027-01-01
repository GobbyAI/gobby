//! Exec-holding subtrees outlive their run for a fixed grace. A run's pre-commit hooks and its
//! cargo launcher are exec'd from paths under the run root, and macOS can scan an exec'd path
//! after the process ends: removing the path first crashes `syspolicyd`. At run end the reaper
//! keeps only `cache/xdg-cache-home/pre-commit` and `assets/cargo-bin`, removes everything
//! else, and marks the root; a later reap removes a marked root once the grace has passed.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use gobby_daemon::nodes::agents::sandbox::reaper::EXEC_GRACE_MARKER;
use tempfile::TempDir;
use uuid::Uuid;

use super::{Home, RUN, RunTmp, TestResult, absent, age, mode, write};

const OTHER: &str = "1c2d3e4f-5a6b-4c7d-8e9f-a0b1c2d3e4f5";
const PAST_GRACE: Duration = Duration::from_secs(2 * 60 * 60);

/// A run root as a finished run leaves it: both exec subtrees, its credential-bearing assets,
/// a private grok home whose auth file links outside the root, and other cache and log files.
struct Root {
    path: PathBuf,
    hook: PathBuf,
    launcher: PathBuf,
}

impl Root {
    fn new(path: PathBuf, outside: &Path) -> TestResult<Self> {
        let hook = path.join("cache/xdg-cache-home/pre-commit/repo1/rust_env/bin/hook");
        let launcher = path.join("assets/cargo-bin/cargo");
        write(&hook, "#!/bin/sh\n")?;
        write(&launcher, "#!/bin/sh\n")?;
        write(&path.join("assets/settings.json"), "{\"secret\":true}")?;
        write(&path.join("assets/prompt.md"), "prompt")?;
        write(&path.join("assets/cargo-runner.mjs"), "runner")?;
        write(&path.join("cache/grok-home/config.toml"), "config")?;
        symlink(
            outside.join("auth.json"),
            path.join("cache/grok-home/auth.json"),
        )?;
        write(&path.join("cache/xdg-cache-home/other/data"), "data")?;
        write(&path.join("cache/other/data"), "data")?;
        write(&path.join("tmp/scratch.txt"), "scratch")?;
        write(&path.join("hooks/hook.json"), "{}")?;
        Ok(Self {
            path,
            hook,
            launcher,
        })
    }

    fn marker(&self) -> PathBuf {
        self.path.join(EXEC_GRACE_MARKER)
    }

    /// Every path left under the root, relative to it, sorted.
    fn remaining(&self) -> TestResult<Vec<String>> {
        let mut found = Vec::new();
        let mut pending = vec![self.path.clone()];
        while let Some(directory) = pending.pop() {
            for entry in fs::read_dir(&directory)? {
                let entry = entry?;
                let path = entry.path();
                let relative = path
                    .strip_prefix(&self.path)?
                    .to_string_lossy()
                    .into_owned();
                if entry.file_type()?.is_dir() {
                    pending.push(path);
                } else {
                    found.push(relative);
                }
            }
        }
        found.sort();
        Ok(found)
    }
}

fn outside() -> TestResult<TempDir> {
    let outside = TempDir::new()?;
    write(&outside.path().join("auth.json"), "token")?;
    Ok(outside)
}

#[test]
fn run_end_keeps_only_exec_subtrees_and_marks_the_root() -> TestResult {
    let home = Home::new()?;
    let outside = outside()?;
    let root = Root::new(home.sandbox_root(RUN), outside.path())?;

    let reaped = home.reaper().reap_roots(RUN)?;

    assert_eq!(reaped.retained_roots, 1);
    assert_eq!(reaped.removed_roots, 0);
    assert_eq!(reaped.skipped_roots, 0);
    assert_eq!(
        root.remaining()?,
        [
            EXEC_GRACE_MARKER,
            "assets/cargo-bin/cargo",
            "cache/xdg-cache-home/pre-commit/repo1/rust_env/bin/hook",
        ]
    );
    assert_eq!(fs::read_to_string(&root.hook)?, "#!/bin/sh\n");
    assert_eq!(fs::read_to_string(&root.launcher)?, "#!/bin/sh\n");
    assert_eq!(mode(&root.marker())?, 0o600);
    assert_eq!(mode(&root.path)?, 0o700);
    assert_eq!(
        fs::read_to_string(outside.path().join("auth.json"))?,
        "token"
    );
    Ok(())
}

#[test]
fn registered_run_tmp_is_removed_at_run_end_even_when_the_root_is_kept() -> TestResult {
    let home = Home::new()?;
    let outside = outside()?;
    let root = Root::new(home.sandbox_root(RUN), outside.path())?;
    let suffix: String = Uuid::new_v4().simple().to_string()[..8].to_owned();
    let run_tmp = RunTmp(fs::canonicalize(std::env::temp_dir())?.join(format!("gobby-{suffix}")));
    write(&run_tmp.0.join("scratch.txt"), "scratch")?;
    write(&root.path.join("tmp-path"), &run_tmp.0.to_string_lossy())?;

    let reaped = home.reaper().reap_roots(RUN)?;

    assert_eq!(reaped.retained_roots, 1);
    assert!(absent(&run_tmp.0));
    assert!(absent(&root.path.join("tmp-path")));
    assert!(root.launcher.exists());
    Ok(())
}

/// Born passing: a root without either exec subtree is removed outright, as before.
#[test]
fn root_without_exec_subtrees_is_removed_outright() -> TestResult {
    let home = Home::new()?;
    let root = home.sandbox_root(RUN);
    write(&root.join("assets/settings.json"), "{}")?;
    write(&root.join("cache/other/data"), "data")?;

    let reaped = home.reaper().reap_roots(RUN)?;

    assert_eq!(reaped.removed_roots, 1);
    assert_eq!(reaped.retained_roots, 0);
    assert!(absent(&root));
    Ok(())
}

/// Born passing: a link on the way to a kept subtree retains nothing, and its target stays.
#[test]
fn a_linked_kept_component_falls_back_to_full_removal() -> TestResult {
    let home = Home::new()?;
    let outside = outside()?;
    let root = home.sandbox_root(RUN);
    write(&outside.path().join("pre-commit/hook"), "#!/bin/sh\n")?;
    write(&root.join("assets/settings.json"), "{}")?;
    fs::create_dir_all(root.join("cache"))?;
    symlink(outside.path(), root.join("cache/xdg-cache-home"))?;

    let reaped = home.reaper().reap_roots(RUN)?;

    assert_eq!(reaped.retained_roots, 0);
    assert_eq!(reaped.removed_roots, 1);
    assert!(absent(&root));
    assert_eq!(
        fs::read_to_string(outside.path().join("pre-commit/hook"))?,
        "#!/bin/sh\n"
    );
    Ok(())
}

#[test]
fn a_later_reap_removes_kept_roots_only_past_the_grace() -> TestResult {
    let home = Home::new()?;
    let outside = outside()?;
    let expired = Root::new(home.sandbox_root(RUN), outside.path())?;
    let fresh = Root::new(home.managed_root(OTHER), outside.path())?;
    home.reaper().reap_roots(RUN)?;
    home.reaper().reap_roots(OTHER)?;
    assert!(expired.marker().exists() && fresh.marker().exists());
    age(&expired.marker(), PAST_GRACE)?;

    home.reaper()
        .reap_roots("2d3e4f5a-6b7c-4d8e-9fa0-b1c2d3e4f5a6")?;

    assert!(absent(&expired.path));
    assert!(fresh.launcher.exists());
    assert_eq!(
        fs::read_to_string(outside.path().join("auth.json"))?,
        "token"
    );
    Ok(())
}

/// The startup sweep prunes and marks a leftover root as a run's end does. A mark that is
/// already there keeps its age, and one past the grace is removed.
#[test]
fn the_startup_sweep_keeps_the_exec_grace() -> TestResult {
    let home = Home::new()?;
    let outside = outside()?;
    let leftover = Root::new(home.sandbox_root(RUN), outside.path())?;
    let roots = [leftover.path.clone()];

    let first = home.reaper().reap_stale(RUN, &roots);

    assert_eq!((first.removed_roots, first.retained_roots), (0, 1));
    assert!(leftover.hook.exists() && leftover.launcher.exists());
    assert!(!leftover.path.join("assets/settings.json").exists());

    age(&leftover.marker(), PAST_GRACE / 4)?;
    let marked = fs::metadata(leftover.marker())?.modified()?;
    let second = home.reaper().reap_stale(RUN, &roots);
    let within = home.reaper().reap_expired(SystemTime::now());

    assert_eq!((second.retained_roots, within.removed_roots), (1, 0));
    assert_eq!(fs::metadata(leftover.marker())?.modified()?, marked);

    age(&leftover.marker(), PAST_GRACE)?;
    let past = home.reaper().reap_expired(SystemTime::now());

    assert_eq!(past.removed_roots, 1);
    assert!(absent(&leftover.path));
    Ok(())
}

/// The grace sweep trusts only a regular marker the daemon owns, and reads no path from it.
#[test]
fn the_grace_sweep_ignores_a_linked_marker() -> TestResult {
    let home = Home::new()?;
    let outside = outside()?;
    let root = Root::new(home.sandbox_root(RUN), outside.path())?;
    home.reaper().reap_roots(RUN)?;
    let marker = root.marker();
    assert!(
        marker.is_file(),
        "the first reap must leave its grace marker"
    );
    fs::remove_file(&marker)?;
    let old = outside.path().join("old-marker");
    write(&old, "")?;
    age(&old, PAST_GRACE)?;
    symlink(&old, &marker)?;

    home.reaper().reap_roots(OTHER)?;

    assert!(root.launcher.exists());
    assert!(old.exists());
    Ok(())
}
