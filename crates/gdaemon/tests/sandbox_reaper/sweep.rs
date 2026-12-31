//! The startup sweep's file half against Python's `_startup_sweep` (:405-496) and
//! `retire_stale_pre_commit_store_spare` (`sandbox_policy.py`:765-780). Which run may be reaped
//! is the caller's decision, so no row here knows a run's status.

use std::fs::{self, File};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use gobby_daemon::nodes::agents::sandbox::reaper::StaleRoots;
use tempfile::TempDir;

use super::{Home, RUN, TestResult, absent, age, write};

const OTHER: &str = "1c2d3e4f-5a6b-4c7d-8e9f-a0b1c2d3e4f5";
const UNKNOWN: &str = "left-by-something-else";
const OLD: Duration = Duration::from_secs(2 * 60 * 60);
const YOUNG: Duration = Duration::from_secs(30 * 60);
const SPARE: &str = ".pre-commit-store-spare";
const PARTIAL: &str = ".pre-commit-store-spare.tmp";

/// A root with one file, last changed `by` ago.
fn root(path: PathBuf, by: Duration) -> TestResult<PathBuf> {
    write(&path.join("tmp/scratch.txt"), "scratch")?;
    dated(&path, by)?;
    Ok(path)
}

/// Dates a directory, which [`age`] cannot open for writing.
fn dated(directory: &Path, by: Duration) -> TestResult {
    File::open(directory)?.set_modified(SystemTime::now() - by)?;
    Ok(())
}

fn listed(stale: &StaleRoots, name: &str) -> Vec<PathBuf> {
    stale.by_name.get(name).cloned().unwrap_or_default()
}

/// Lists as a daemon that has just started.
fn list(home: &Home) -> StaleRoots {
    let now = SystemTime::now();
    home.reaper().stale_roots(now, now)
}

#[test]
fn roots_older_than_an_hour_are_listed_under_both_parents() -> TestResult {
    let home = Home::new()?;
    let sandbox = root(home.sandbox_root(RUN), OLD)?;
    let managed = root(home.managed_root(OTHER), OLD)?;
    let unknown = root(home.managed_root(UNKNOWN), OLD)?;
    let young = root(
        home.sandbox_root("2d3e4f5a-6b7c-4d8e-9fa0-b1c2d3e4f5a6"),
        YOUNG,
    )?;

    let stale = list(&home);

    assert_eq!(listed(&stale, RUN), [sandbox]);
    assert_eq!(listed(&stale, OTHER), [managed]);
    assert_eq!(listed(&stale, UNKNOWN), [unknown]);
    assert_eq!(stale.by_name.len(), 3, "the young root is left out");
    assert_eq!(stale.skipped_roots, 0);
    assert!(young.exists());
    Ok(())
}

/// A live web chat has a root and no run row. The sweep can start late, so the hour alone
/// would list it.
#[test]
fn a_root_newer_than_the_boot_is_left_alone_at_any_age() -> TestResult {
    let home = Home::new()?;
    let leftover = root(home.sandbox_root(RUN), 3 * OLD)?;
    let chat = root(home.sandbox_root(OTHER), OLD)?;
    let now = SystemTime::now();

    let stale = home.reaper().stale_roots(now - 2 * OLD, now);

    assert_eq!(listed(&stale, RUN), [leftover]);
    assert_eq!(listed(&stale, OTHER), Vec::<PathBuf>::new());
    assert!(chat.exists());
    Ok(())
}

#[test]
fn only_the_old_root_of_a_run_is_reaped() -> TestResult {
    let home = Home::new()?;
    let old = root(home.sandbox_root(RUN), OLD)?;
    let young = root(home.managed_root(RUN), YOUNG)?;

    let stale = list(&home);
    let reaped = home.reaper().reap_stale(RUN, &listed(&stale, RUN));

    assert_eq!(reaped.removed_roots, 1);
    assert!(reaped.removed_bytes > 0);
    assert!(absent(&old));
    assert!(young.join("tmp/scratch.txt").is_file());
    Ok(())
}

#[test]
fn the_newest_log_and_its_settings_are_kept_or_the_root_stays() -> TestResult {
    let home = Home::new()?;
    for (path, by) in [
        (home.sandbox_root(RUN), 2 * OLD),
        (home.managed_root(RUN), OLD),
        (home.sandbox_root(OTHER), OLD),
    ] {
        let log = path.join("logs/violations.jsonl");
        write(&log, &format!("{}\n", by.as_secs()))?;
        write(
            &path.join("assets/settings.json"),
            &by.as_secs().to_string(),
        )?;
        age(&log, by)?;
        dated(&path, by)?;
    }
    let stale = list(&home);

    let kept = home.reaper().reap_stale(RUN, &listed(&stale, RUN));

    let log = home.retention().join(format!("{RUN}.jsonl"));
    let settings = home.retention().join(format!("{RUN}.settings.json"));
    assert_eq!(kept.retained_violation_log, Some(log.clone()));
    assert_eq!(kept.retained_settings, Some(settings.clone()));
    assert_eq!(fs::read_to_string(log)?, format!("{}\n", OLD.as_secs()));
    assert_eq!(fs::read_to_string(settings)?, OLD.as_secs().to_string());
    assert!(absent(&home.sandbox_root(RUN)) && absent(&home.managed_root(RUN)));

    // A file where the retention directory belongs makes every copy fail.
    fs::remove_dir_all(home.retention())?;
    write(&home.retention(), "not a directory")?;
    let failed = home.reaper().reap_stale(OTHER, &listed(&stale, OTHER));

    assert_eq!((failed.removed_roots, failed.skipped_roots), (0, 1));
    assert_eq!(failed.first_skipped_path, Some(home.sandbox_root(OTHER)));
    assert_eq!(failed.retained_violation_log, None);
    assert!(home.sandbox_root(OTHER).exists());
    Ok(())
}

/// Gives a directory its write access back, so the temporary home can be removed.
struct ReadOnly(PathBuf);

impl ReadOnly {
    fn new(path: PathBuf) -> TestResult<Self> {
        fs::set_permissions(&path, fs::Permissions::from_mode(0o500))?;
        Ok(Self(path))
    }
}

impl Drop for ReadOnly {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
    }
}

#[test]
fn a_root_that_cannot_be_removed_is_skipped_and_the_next_one_goes() -> TestResult {
    let home = Home::new()?;
    let stuck = root(home.sandbox_root(RUN), OLD)?;
    let next = root(home.managed_root(OTHER), OLD)?;
    let stale = list(&home);
    let _guard = ReadOnly::new(home.path().join("run/sandbox"))?;

    let first = home.reaper().reap_stale(RUN, &listed(&stale, RUN));
    let second = home.reaper().reap_stale(OTHER, &listed(&stale, OTHER));

    assert_eq!((first.removed_roots, first.skipped_roots), (0, 1));
    assert_eq!(first.first_skipped_path, Some(stuck));
    assert_eq!((second.removed_roots, second.skipped_roots), (1, 0));
    assert!(absent(&next));
    Ok(())
}

#[test]
fn links_are_never_followed() -> TestResult {
    let home = Home::new()?;
    let outside = TempDir::new()?;
    let behind_parent = root(outside.path().join("parent").join(RUN), OLD)?;
    let behind_entry = root(outside.path().join("entry"), OLD)?;
    // One parent is a link, and the other holds a linked entry.
    fs::create_dir_all(home.path().join("run"))?;
    symlink(
        outside.path().join("parent"),
        home.path().join("run/sandbox"),
    )?;
    let entry = home.managed_root(OTHER);
    fs::create_dir_all(entry.parent().ok_or("the entry has no parent")?)?;
    symlink(&behind_entry, &entry)?;
    // A link keeps its own date, so the clock moves instead.
    let later = SystemTime::now() + OLD;

    let stale = home.reaper().stale_roots(later, later);
    let reaped = home.reaper().reap_stale(OTHER, &listed(&stale, OTHER));

    assert_eq!(listed(&stale, OTHER), std::slice::from_ref(&entry));
    assert_eq!(stale.by_name.len(), 1, "a linked parent is left alone");
    assert_eq!(reaped.removed_roots, 1);
    assert!(absent(&entry));
    assert!(behind_parent.join("tmp/scratch.txt").is_file());
    assert!(behind_entry.join("tmp/scratch.txt").is_file());
    Ok(())
}

#[test]
fn missing_parents_leave_nothing_to_sweep() -> TestResult {
    let home = Home::new()?;

    assert_eq!(list(&home), StaleRoots::default());
    Ok(())
}

#[test]
fn a_leftover_spare_and_its_partial_clone_are_swept_at_any_age() -> TestResult {
    let home = Home::new()?;
    let spare = root(home.managed_root(SPARE), Duration::ZERO)?;
    let partial = root(home.managed_root(PARTIAL), Duration::ZERO)?;

    let stale = list(&home);

    assert!(absent(&spare) && absent(&partial), "both are moved aside");
    assert_eq!(stale.by_name.len(), 2);
    for (name, roots) in &stale.by_name {
        assert!(name.starts_with(&format!("{SPARE}.stale-")), "{name}");
        assert_eq!(home.reaper().reap_stale(name, roots).removed_roots, 1);
        assert!(roots.iter().all(|path| absent(path)));
    }
    Ok(())
}
