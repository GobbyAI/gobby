use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

use super::{OperatorDirectory, resolve_home, resolve_or_create_home};

#[test]
fn resolves_the_home_once_and_admits_readable_operator_directories() {
    let temporary = tempfile::tempdir().unwrap();
    let base = temporary.path().canonicalize().unwrap();
    let home = base.join("home");
    let alias = base.join("alias");
    fs::create_dir(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o755)).unwrap();
    symlink(&home, &alias).unwrap();

    let resolved = resolve_home(&alias).unwrap();
    assert_eq!(resolved, home);
    let state = OperatorDirectory::create(&resolved.join(".gobby")).unwrap();
    state
        .replace(OsStr::new("bootstrap.yaml"), b"version: 1\n", 0o600)
        .unwrap();
    let written = home.join(".gobby/bootstrap.yaml");
    assert_eq!(fs::read(&written).unwrap(), b"version: 1\n");
    assert_eq!(
        fs::metadata(written).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn creates_a_missing_home_below_an_existing_alias() {
    let temporary = tempfile::tempdir().unwrap();
    let base = temporary.path().canonicalize().unwrap();
    let real = base.join("real");
    let alias = base.join("alias");
    fs::create_dir(&real).unwrap();
    symlink(&real, &alias).unwrap();

    let home = resolve_or_create_home(&alias.join("state/node")).unwrap();
    assert_eq!(home, real.join("state/node"));
    for path in [real.join("state"), home] {
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
}

#[test]
fn refuses_a_dangling_alias_or_parent_traversal_in_the_missing_home_suffix() {
    let temporary = tempfile::tempdir().unwrap();
    let base = temporary.path().canonicalize().unwrap();
    let missing = base.join("missing");
    let dangling = base.join("dangling");
    symlink(&missing, &dangling).unwrap();

    assert!(resolve_or_create_home(&dangling.join("node")).is_err());
    assert!(resolve_or_create_home(&base.join("missing/../node")).is_err());
    assert!(!missing.exists());
    assert!(!base.join("node").exists());
}

#[test]
fn rejects_replaced_directory_before_publication() {
    let temporary = tempfile::tempdir().unwrap();
    let base = temporary.path().canonicalize().unwrap();
    let path = base.join("state");
    let displaced = base.join("displaced");
    let held = OperatorDirectory::create(&path).unwrap();
    fs::rename(&path, &displaced).unwrap();
    fs::create_dir(&path).unwrap();

    assert!(
        held.replace(OsStr::new("bootstrap.yaml"), b"version: 1\n", 0o600)
            .is_err()
    );
    assert_eq!(fs::read_dir(path).unwrap().count(), 0);
    assert_eq!(fs::read_dir(displaced).unwrap().count(), 0);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn creates_a_pin_without_clobbering_and_removes_it_idempotently() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let directory = OperatorDirectory::open(&root).unwrap();
    let name = OsStr::new("test-pin.pem");
    directory.create_file(name, b"first pin", 0o600).unwrap();
    let error = directory
        .create_file(name, b"replacement", 0o600)
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(root.join(name)).unwrap(), b"first pin");
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);

    directory.remove_file(name).unwrap();
    directory.remove_file(name).unwrap();
    assert_eq!(fs::read_dir(root).unwrap().count(), 0);
}

#[test]
fn serializes_access_with_the_named_private_file_lock() {
    use gobby_core::durable_file::try_exclusive_lock;

    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let directory = OperatorDirectory::open(&root).unwrap();
    let lockfile = OsStr::new(".bootstrap.yaml.lock");
    let held = directory.lock(lockfile).unwrap();
    let separate = directory.open_file(lockfile, true).unwrap().unwrap();
    assert!(!try_exclusive_lock(&separate).unwrap());
    drop(held);
    assert!(try_exclusive_lock(&separate).unwrap());
}
