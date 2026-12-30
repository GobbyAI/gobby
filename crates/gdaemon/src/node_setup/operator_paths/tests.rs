use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

use super::{OperatorDirectory, resolve_home};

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
