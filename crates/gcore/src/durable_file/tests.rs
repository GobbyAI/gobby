use std::fs;
use std::io::ErrorKind;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use super::{durable_replace, durable_replace_with_temp_name, exclusive_file_lock};

const NEW_BYTES: &[u8] = b"datastore_mode: local\napi_key_id: fixture-new\n";
const OLD_BYTES: &[u8] = b"datastore_mode: local\napi_key_id: fixture-old\n";

fn bootstrap_in(directory: &Path) -> PathBuf {
    let path = directory.join("bootstrap.yaml");
    assert!(
        path.starts_with(directory),
        "the bootstrap is under the temp dir"
    );
    path
}

/// The permission bits of the entry at `path`, without following a symlink.
fn entry_mode(path: &Path) -> Option<u32> {
    fs::symlink_metadata(path)
        .ok()
        .map(|metadata| metadata.permissions().mode() & 0o777)
}

/// Every `.bootstrap.yaml.*.tmp` entry left in `directory`.
fn leftover_temps(directory: &Path) -> Vec<String> {
    let entries = fs::read_dir(directory).expect("the temp dir lists");
    entries
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.starts_with(".bootstrap.yaml.") && name.ends_with(".tmp"))
        .collect()
}

/// A directory made read-only for the guard's lifetime; dropping it restores 0755.
struct ReadOnlyDir(PathBuf);

impl ReadOnlyDir {
    fn new(path: &Path) -> Self {
        fs::set_permissions(path, fs::Permissions::from_mode(0o555)).expect("chmod 0555");
        Self(path.to_owned())
    }
}

impl Drop for ReadOnlyDir {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
    }
}

#[test]
fn replace_writes_mode_0600_and_reads_back() {
    let temp = tempfile::tempdir().expect("temp dir");
    let path = bootstrap_in(temp.path());

    let replaced = durable_replace(&path, NEW_BYTES, 0o600);

    assert!(replaced.is_ok(), "{replaced:?}");
    assert_eq!(
        fs::read(&path).ok().as_deref(),
        Some(NEW_BYTES),
        "the file holds the bytes"
    );
    assert_eq!(entry_mode(&path), Some(0o600), "the file mode is 0600");
    assert_eq!(leftover_temps(temp.path()), Vec::<String>::new());
}

#[test]
fn a_symlinked_bootstrap_is_replaced_not_written_through() {
    let temp = tempfile::tempdir().expect("temp dir");
    let outside = tempfile::tempdir().expect("outside dir");
    let target = outside.path().join("target.yaml");
    fs::write(&target, OLD_BYTES).expect("write the symlink target");
    let path = bootstrap_in(temp.path());
    std::os::unix::fs::symlink(&target, &path).expect("symlink the bootstrap");

    let replaced = durable_replace(&path, NEW_BYTES, 0o600);

    assert!(replaced.is_ok(), "{replaced:?}");
    assert_eq!(
        fs::read(&target).ok().as_deref(),
        Some(OLD_BYTES),
        "the symlink target is unchanged"
    );
    let regular = fs::symlink_metadata(&path)
        .ok()
        .map(|metadata| metadata.file_type().is_file());
    assert_eq!(regular, Some(true), "bootstrap.yaml is now a regular file");
    assert_eq!(entry_mode(&path), Some(0o600));
    assert_eq!(fs::read(&path).ok().as_deref(), Some(NEW_BYTES));
}

#[test]
fn temp_file_is_created_exclusively() {
    let temp = tempfile::tempdir().expect("temp dir");
    let path = bootstrap_in(temp.path());
    fs::write(&path, OLD_BYTES).expect("write the destination");
    let temp_name = ".bootstrap.yaml.fixture.tmp";
    fs::write(temp.path().join(temp_name), b"squatter").expect("occupy the temp path");

    let replaced = durable_replace_with_temp_name(&path, NEW_BYTES, 0o600, temp_name);

    assert_eq!(
        replaced.map_err(|error| error.kind()),
        Err(ErrorKind::AlreadyExists),
        "an existing temp entry fails the replace"
    );
    assert_eq!(
        fs::read(&path).ok().as_deref(),
        Some(OLD_BYTES),
        "the destination is unchanged"
    );
}

#[test]
fn failed_write_removes_the_temp_file() {
    let temp = tempfile::tempdir().expect("temp dir");
    let directory = temp.path().join("read-only");
    fs::create_dir(&directory).expect("create the bootstrap dir");
    let path = bootstrap_in(&directory);
    fs::write(&path, OLD_BYTES).expect("write the destination");
    let read_only = ReadOnlyDir::new(&directory);

    let replaced = durable_replace(&path, NEW_BYTES, 0o600);

    drop(read_only);
    assert!(
        replaced.is_err(),
        "a replace into a read-only directory fails: {replaced:?}"
    );
    assert_eq!(leftover_temps(&directory), Vec::<String>::new());
    assert_eq!(fs::read(&path).ok().as_deref(), Some(OLD_BYTES));
}

#[test]
fn lock_excludes_a_second_open_file_description() {
    let temp = tempfile::tempdir().expect("temp dir");
    let path = bootstrap_in(temp.path());
    let lock_path = temp.path().join(".bootstrap.yaml.lock");

    let lock = exclusive_file_lock(&path);

    assert!(lock.is_ok(), "{lock:?}");
    let second = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .expect("the lock file exists while the lock is held");
    // SAFETY: `flock` reads only the descriptor, which `second` owns and keeps open for the call.
    let status = unsafe { libc::flock(second.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    let outcome = (status == 0)
        .then_some(())
        .ok_or_else(|| std::io::Error::last_os_error().raw_os_error());
    assert_eq!(
        outcome,
        Err(Some(libc::EWOULDBLOCK)),
        "a second open file description cannot take the held lock"
    );
    assert_eq!(
        entry_mode(&lock_path),
        Some(0o600),
        "the lock file mode is 0600"
    );
    drop(lock);
}

#[test]
fn lock_holds_the_exact_requested_path() -> std::io::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("cache").join("transcript-index.lock");
    let lock = super::exclusive_lock_file(&path)?;
    let probe = fs::OpenOptions::new().read(true).write(true).open(&path)?;
    assert!(!super::try_exclusive_lock(&probe)?);
    assert_eq!(entry_mode(&path), Some(0o600));
    drop(lock);
    assert!(super::try_exclusive_lock(&probe)?);
    Ok(())
}

/// The lock file is opened and its mode set at a path that others may have prepared, so a link
/// there must not lead the change to another file.
#[test]
fn a_lock_that_is_no_plain_file_is_refused_untouched() -> std::io::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = bootstrap_in(temp.path());
    let lock_path = temp.path().join(".bootstrap.yaml.lock");
    let other = temp.path().join("other");
    fs::write(&other, "other")?;
    fs::set_permissions(&other, fs::Permissions::from_mode(0o644))?;
    let refused = |case: &str| {
        assert!(exclusive_file_lock(&path).is_err(), "{case}: waited for");
        assert!(
            super::try_exclusive_file_lock(&path).is_err(),
            "{case}: tried"
        );
        assert_eq!(entry_mode(&other), Some(0o644), "{case}: the mode changed");
    };

    std::os::unix::fs::symlink(&other, &lock_path)?;
    refused("a symlink");
    fs::remove_file(&lock_path)?;
    fs::hard_link(&other, &lock_path)?;
    refused("a hard link");
    fs::remove_file(&lock_path)?;
    fs::create_dir(&lock_path)?;
    refused("a directory");
    fs::remove_dir(&lock_path)?;
    std::os::unix::fs::symlink(temp.path().join("absent"), &lock_path)?;
    refused("a dangling symlink");
    assert!(!temp.path().join("absent").exists());

    fs::remove_file(&lock_path)?;
    let held = exclusive_file_lock(&path)?;
    assert!(super::try_exclusive_file_lock(&path)?.is_none());
    drop(held);
    assert!(super::try_exclusive_file_lock(&path)?.is_some());
    Ok(())
}

/// Dropping the lock frees it even while a child still holds a copy of its description, so a
/// waiter is never kept out because this process was starting a child.
#[test]
fn dropping_a_file_lock_frees_it_while_a_child_holds_a_copy() -> anyhow::Result<()> {
    use crate::mid_spawn::{MidSpawnChild, lock_is_free};

    let directory = tempfile::tempdir()?;
    let path = bootstrap_in(directory.path());
    let lock = exclusive_file_lock(&path)?;
    let child = MidSpawnChild::start()?;
    drop(lock);
    let free = lock_is_free(&directory.path().join(".bootstrap.yaml.lock"))?;
    child.finish()?;
    assert!(
        free,
        "the dropped lock stayed held through the child's copy"
    );
    Ok(())
}
