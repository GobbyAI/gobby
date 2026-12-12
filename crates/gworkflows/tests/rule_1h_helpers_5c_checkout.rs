#![cfg(unix)]

use std::{fs, path::Path};

// Green binds definition_pins::projection::read_checkout_source. No test
// creates links or special files; the only filesystem state is the fixture.
fn read_checkout_source(root: &Path, path: &Path, limit: usize) -> Result<Option<Vec<u8>>, ()> {
    gobby_workflows::condition::helpers::definition_pins::projection::read_checkout_source(
        root, path, limit,
    )
    .map_err(|_| ())
}

#[test]
fn checkout_reader_returns_regular_file_bytes() {
    let fixture = tempfile::tempdir().expect("fixture root");
    let root = fixture.path().join("checkout");
    let directory = root.join("docs");
    fs::create_dir_all(&directory).expect("fixture directory");
    let path = directory.join("note.py");
    fs::write(&path, b"value = 1\n").expect("fixture regular file");
    let actual = read_checkout_source(&root, &path, 1024).expect("regular confined source");
    assert_eq!(actual.as_deref(), Some(b"value = 1\n".as_slice()));
}

#[test]
fn checkout_reader_returns_none_for_missing_leaf() {
    let fixture = tempfile::tempdir().expect("fixture root");
    let root = fixture.path().join("checkout");
    let directory = root.join("docs");
    fs::create_dir_all(&directory).expect("fixture directory");
    let path = directory.join("missing.py");
    assert!(
        read_checkout_source(&root, &path, 1024)
            .expect("missing leaf")
            .is_none()
    );
}

#[test]
fn checkout_reader_refuses_a_directory_leaf() {
    let fixture = tempfile::tempdir().expect("fixture root");
    let root = fixture.path().join("checkout");
    let directory = root.join("docs");
    fs::create_dir_all(&directory).expect("fixture directory");
    assert!(read_checkout_source(&root, &directory, 1024).is_err());
}
