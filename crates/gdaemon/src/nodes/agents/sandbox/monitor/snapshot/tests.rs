use super::{BacklogKind, retain_backlog_snapshot, retain_with_sync};
use crate::nodes::agents::sandbox::monitor::lock_directory;
use std::fs::{self, File, Permissions};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;

fn private_directory(path: &Path) -> tempfile::TempDir {
    let directory = tempfile::tempdir_in(path).unwrap();
    fs::set_permissions(directory.path(), Permissions::from_mode(0o700)).unwrap();
    directory
}

#[test]
fn startup_retains_monitor_snapshot_from_held_directories() {
    let root = tempfile::tempdir().unwrap();
    let monitor = private_directory(root.path());
    let retention = private_directory(root.path());
    let lock = lock_directory(monitor.path()).unwrap();
    let held_monitor = File::open(monitor.path()).unwrap();
    let held_retention = File::open(retention.path()).unwrap();
    let source_name = "run-1.srt-backlog.jsonl.active";
    let source = monitor.path().join(source_name);
    fs::write(&source, b"one\ntwo\n").unwrap();
    fs::set_permissions(&source, Permissions::from_mode(0o600)).unwrap();
    let moved = root.path().join("moved");
    fs::rename(monitor.path(), &moved).unwrap();
    fs::create_dir(monitor.path()).unwrap();
    fs::write(&source, b"replacement\n").unwrap();

    let snapshot = retain_backlog_snapshot(
        &held_monitor,
        &held_retention,
        &lock,
        "run-1",
        BacklogKind::Active,
        8,
    )
    .unwrap()
    .expect("snapshot from held directory");

    assert_eq!(snapshot.source_name, source_name);
    let original = moved.join(source_name);
    assert_eq!(
        snapshot.source.metadata().unwrap().ino(),
        fs::metadata(&original).unwrap().ino()
    );
    let retained = retention.path().join(snapshot.retained_name);
    assert_eq!(fs::read(&retained).unwrap(), b"one\ntwo\n");
    assert_eq!(fs::metadata(retained).unwrap().mode() & 0o777, 0o600);
    assert_eq!(fs::read(original).unwrap(), b"one\ntwo\n");
    assert_eq!(fs::read(source).unwrap(), b"replacement\n");
}

#[test]
fn startup_refuses_unbound_or_unretainable_monitor_snapshot() {
    let root = tempfile::tempdir().unwrap();
    let monitor = private_directory(root.path());
    let retention = private_directory(root.path());
    let other_monitor = private_directory(root.path());
    let lock = lock_directory(monitor.path()).unwrap();
    let unrelated_lock = lock_directory(other_monitor.path()).unwrap();
    let held_monitor = File::open(monitor.path()).unwrap();
    let held_retention = File::open(retention.path()).unwrap();
    let source = monitor.path().join("run-1.srt-backlog.jsonl");
    let retain = |lock, limit| {
        retain_backlog_snapshot(
            &held_monitor,
            &held_retention,
            lock,
            "run-1",
            BacklogKind::Pending,
            limit,
        )
    };

    assert!(retain(&lock, 16).unwrap().is_none());
    fs::write(&source, b"log\n").unwrap();
    fs::set_permissions(&source, Permissions::from_mode(0o600)).unwrap();
    assert!(retain(&unrelated_lock, 16).is_err());
    assert!(retain(&lock, 3).is_err());
    assert_eq!(fs::read(&source).unwrap(), b"log\n");
    let outside = root.path().join("outside");
    fs::rename(&source, &outside).unwrap();
    symlink(&outside, &source).unwrap();
    assert!(retain(&lock, 16).is_err());
    assert!(fs::symlink_metadata(&source).unwrap().is_symlink());
    assert_eq!(fs::read_dir(retention.path()).unwrap().count(), 0);
}

#[test]
fn startup_retries_monitor_snapshot_at_same_name_after_sync_failure() {
    let root = tempfile::tempdir().unwrap();
    let monitor = private_directory(root.path());
    let retention = private_directory(root.path());
    let lock = lock_directory(monitor.path()).unwrap();
    let held_monitor = File::open(monitor.path()).unwrap();
    let held_retention = File::open(retention.path()).unwrap();
    let source = monitor.path().join("run-1.srt-backlog.jsonl");
    fs::write(&source, b"log\n").unwrap();
    fs::set_permissions(&source, Permissions::from_mode(0o600)).unwrap();

    let failed = retain_with_sync(
        &held_monitor,
        &held_retention,
        &lock,
        "run-1",
        BacklogKind::Pending,
        16,
        |_| {
            Err(io::Error::other(
                "injected retention directory sync failure",
            ))
        },
    );
    assert!(failed.is_err());
    let visible = fs::read_dir(retention.path())
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(fs::read(visible.path()).unwrap(), b"log\n");

    let retried = retain_backlog_snapshot(
        &held_monitor,
        &held_retention,
        &lock,
        "run-1",
        BacklogKind::Pending,
        16,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        visible.file_name().as_os_str(),
        std::ffi::OsStr::new(&retried.retained_name)
    );
    assert_eq!(fs::read_dir(retention.path()).unwrap().count(), 1);
    assert_eq!(fs::read(visible.path()).unwrap(), b"log\n");
    assert_eq!(fs::read(source).unwrap(), b"log\n");
}
