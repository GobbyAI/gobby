//! Windows marker mutations against isolated NTFS fixtures.

use std::fs;
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::fs::symlink_file;
use std::path::Path;
use std::ptr;

use gobby_core::project_metadata::{MAX_LOCK_WAIT, Metadata, lock};
use serde_json::{Value, json};
use windows_sys::Win32::Foundation::{ERROR_PRIVILEGE_NOT_HELD, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;

fn create_gobby(root: &Path, attributes: &SECURITY_ATTRIBUTES) {
    let path: Vec<u16> = root
        .join(".gobby")
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect();
    // SAFETY: path is NUL-terminated and the caller owns the security descriptor.
    let created = unsafe { CreateDirectoryW(path.as_ptr(), attributes) };
    assert_ne!(created, 0, "{}", io::Error::last_os_error());
}

fn private_gobby(root: &Path) {
    gobby_with_dacl(root, "D:P(A;;GA;;;OW)");
}

fn metadata(name: &str) -> Metadata {
    let Value::Object(metadata) = json!({"id": "fixture", "name": name, "retain": true}) else {
        unreachable!("object literal");
    };
    metadata
}

fn check_changed(result: io::Result<()>) {
    if let Err(error) = result {
        assert!(
            error
                .to_string()
                .starts_with("project marker changed, but directory durability is uncertain:"),
            "{error}"
        );
    }
}

fn assert_no_staging_files(root: &Path) {
    let names: Vec<_> = fs::read_dir(root.join(".gobby"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(
        names
            .iter()
            .all(|name| name == "project.json" || name == ".project.json.lock"),
        "{names:?}"
    );
}

#[test]
fn windows_marker_publish_preserves_the_first_writer() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    private_gobby(root);
    let guard = lock(root, MAX_LOCK_WAIT).unwrap();
    let original = metadata("Original");

    check_changed(guard.publish(&original).map(|published| assert!(published)));

    assert!(!guard.publish(&metadata("Second")).unwrap());
    assert_eq!(guard.read().unwrap(), Some(original));
    assert_no_staging_files(root);
}

#[test]
fn windows_marker_replace_and_remove_use_the_held_directory() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    private_gobby(root);
    let marker = root.join(".gobby/project.json");
    fs::write(&marker, serde_json::to_vec(&metadata("Original")).unwrap()).unwrap();
    let guard = lock(root, MAX_LOCK_WAIT).unwrap();
    let updated = metadata("Updated");

    let renamed = root.join("former-gobby");
    assert!(fs::rename(root.join(".gobby"), renamed).is_err());
    check_changed(guard.replace(&updated));
    assert_eq!(guard.read().unwrap(), Some(updated));

    check_changed(guard.remove());
    assert_eq!(guard.read().unwrap(), None);
    assert_no_staging_files(root);
}

#[test]
fn windows_marker_mutation_refuses_multiply_linked_metadata() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    private_gobby(root);
    let marker = root.join(".gobby/project.json");
    let alias = root.join("same-fixture.json");
    let original = serde_json::to_vec(&metadata("Original")).unwrap();
    fs::write(&marker, &original).unwrap();
    fs::hard_link(&marker, &alias).unwrap();
    let guard = lock(root, MAX_LOCK_WAIT).unwrap();

    assert_eq!(
        guard.replace(&metadata("Updated")).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        guard.remove().unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(fs::read(marker).unwrap(), original);
    assert_eq!(fs::read(alias).unwrap(), original);
    assert_no_staging_files(root);
}

#[test]
fn windows_marker_mutation_refuses_reparse_metadata() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    private_gobby(root);
    let marker = root.join(".gobby/project.json");
    let other = root.join("ordinary-fixture.json");
    let original = serde_json::to_vec(&metadata("Original")).unwrap();
    fs::write(&other, &original).unwrap();
    if let Err(error) = symlink_file(&other, &marker) {
        if error.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD as i32) {
            // CI needs Developer Mode or the symbolic-link privilege for this case.
            eprintln!("Windows symbolic-link privilege is unavailable");
            return;
        }
        panic!("create fixture marker symlink: {error}");
    }
    let guard = lock(root, MAX_LOCK_WAIT).unwrap();

    assert_eq!(
        guard.replace(&metadata("Updated")).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        guard.remove().unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert!(fs::symlink_metadata(marker).unwrap().is_symlink());
    assert_eq!(fs::read(other).unwrap(), original);
    assert_no_staging_files(root);
}

#[test]
fn windows_marker_mutation_requires_trusted_directory_write_access() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    gobby_with_dacl(root, "D:P(A;;GA;;;WD)");
    let guard = lock(root, MAX_LOCK_WAIT).unwrap();

    assert_eq!(
        guard.publish(&metadata("New")).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(guard.read().unwrap(), None);
    assert_no_staging_files(root);
}

fn gobby_with_dacl(root: &Path, dacl: &str) {
    let descriptor: Vec<_> = dacl.encode_utf16().chain([0]).collect();
    let mut converted = ptr::null_mut();
    // SAFETY: descriptor is NUL-terminated and converted is a writable out-parameter.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            descriptor.as_ptr(),
            SDDL_REVISION_1,
            &mut converted,
            ptr::null_mut(),
        )
    };
    assert_ne!(ok, 0, "{}", io::Error::last_os_error());
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: converted,
        bInheritHandle: 0,
    };
    create_gobby(root, &attributes);
    // SAFETY: this function owns the successful conversion's LocalAlloc allocation.
    unsafe { LocalFree(converted) };
}
