use std::fs::{self, File};
use std::os::unix::fs::symlink;
use std::time::{Duration, UNIX_EPOCH};

use super::*;

const CUTOFF: Duration = Duration::from_secs(3600);
const ONE_SECOND: Duration = Duration::from_secs(1);

fn write_at(path: &Path, modified: SystemTime) {
    let file = File::create(path).unwrap();
    file.set_modified(modified).unwrap();
}

#[test]
fn removes_only_entries_strictly_older_than_one_hour() {
    let root = tempfile::tempdir().unwrap();
    let now = UNIX_EPOCH + Duration::from_secs(100_000);
    let stale = root.path().join("prompt-stale.txt");
    let exact = root.path().join("prompt-exact.txt");
    let fresh = root.path().join("prompt-fresh.txt");
    let future = root.path().join("prompt-future.txt");
    let subdir = root.path().join("nested");
    fs::create_dir(&subdir).unwrap();
    let nested = subdir.join("prompt-nested.txt");
    write_at(&stale, now - CUTOFF - ONE_SECOND);
    write_at(&exact, now - CUTOFF);
    write_at(&fresh, now - CUTOFF + ONE_SECOND);
    write_at(&future, now + ONE_SECOND);
    write_at(&nested, now - CUTOFF - ONE_SECOND);
    File::open(&subdir)
        .unwrap()
        .set_modified(now - CUTOFF - ONE_SECOND)
        .unwrap();

    assert_eq!(sweep_prompt_files(root.path(), now), 1);
    assert!(!stale.exists());
    assert!(exact.is_file());
    assert!(fresh.is_file());
    assert!(future.is_file());
    assert!(nested.is_file());
    assert_eq!(sweep_prompt_files(root.path(), now), 0);
}

#[test]
fn missing_or_non_directory_prompt_path_is_a_noop() {
    let root = tempfile::tempdir().unwrap();
    let now = UNIX_EPOCH + Duration::from_secs(100_000);
    let missing = root.path().join("missing");
    let file = root.path().join("regular-file");
    write_at(&file, now - CUTOFF - ONE_SECOND);

    assert_eq!(sweep_prompt_files(&missing, now), 0);
    assert_eq!(sweep_prompt_files(&file, now), 0);
    assert!(file.is_file());
}

#[test]
fn refuses_a_symlinked_prompt_directory_without_touching_its_target() {
    let root = tempfile::tempdir().unwrap();
    let now = UNIX_EPOCH + Duration::from_secs(100_000);
    let target = root.path().join("outside");
    fs::create_dir(&target).unwrap();
    let stale = target.join("prompt-stale.txt");
    write_at(&stale, now - CUTOFF - ONE_SECOND);
    let link = root.path().join("gobby-prompts");
    symlink(&target, &link).unwrap();

    assert_eq!(sweep_prompt_files(&link, now), 0);
    assert_eq!(sweep_prompt_files(&link.join("."), now), 0);
    assert!(link.is_symlink());
    assert!(stale.is_file());
}

#[test]
fn ages_child_symlinks_by_their_targets_without_deleting_the_targets() {
    let root = tempfile::tempdir().unwrap();
    let prompts = root.path().join("gobby-prompts");
    fs::create_dir(&prompts).unwrap();
    let now = UNIX_EPOCH + Duration::from_secs(100_000);
    let stale = root.path().join("stale-target.txt");
    let fresh = root.path().join("fresh-target.txt");
    write_at(&stale, now - CUTOFF - ONE_SECOND);
    write_at(&fresh, now);
    let stale_link = prompts.join("stale-link");
    let fresh_link = prompts.join("fresh-link");
    let dangling = prompts.join("dangling-link");
    symlink(&stale, &stale_link).unwrap();
    symlink(&fresh, &fresh_link).unwrap();
    symlink(root.path().join("missing-target"), &dangling).unwrap();

    assert_eq!(sweep_prompt_files(&prompts, now), 1);
    assert!(!stale_link.is_symlink());
    assert!(stale.is_file());
    assert!(fresh_link.is_symlink());
    assert!(fresh.is_file());
    assert!(dangling.is_symlink());
}
