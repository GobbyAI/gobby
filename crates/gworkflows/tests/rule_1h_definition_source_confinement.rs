#![cfg(unix)]
//! Pins that the local checkout reader refuses any source a symlink places outside the
//! checkout, and still reads a regular file and reports a missing leaf.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use gobby_workflows::condition::helpers::definition_pins::projection::read_checkout_source;

const OUTSIDE_BYTES: &[u8] = b"outside = 1\n";
const INSIDE_BYTES: &[u8] = b"inside = 2\n";
const LIMIT: usize = 4096;

/// A canonical temporary root holding `checkout/` and a sibling `outside/f.py`.
fn fixture() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    // macOS places temporary directories under a /var symlink.
    let root = fs::canonicalize(dir.path()).expect("canonical tempdir");
    fs::create_dir(root.join("checkout")).expect("checkout dir");
    fs::create_dir(root.join("outside")).expect("outside dir");
    fs::write(root.join("outside/f.py"), OUTSIDE_BYTES).expect("outside file");
    (dir, root)
}

fn checkout(root: &Path) -> PathBuf {
    root.join("checkout")
}

#[test]
fn symlinked_directory_out_of_the_checkout_is_refused() {
    let (_dir, root) = fixture();
    let checkout = checkout(&root);
    symlink("../outside", checkout.join("sub")).expect("directory symlink");
    let result = read_checkout_source(&checkout, &checkout.join("sub/f.py"), LIMIT);
    assert!(
        result.is_err(),
        "read through a directory symlink: {result:?}"
    );
}

#[test]
fn symlinked_leaf_out_of_the_checkout_is_refused() {
    let (_dir, root) = fixture();
    let checkout = checkout(&root);
    symlink(root.join("outside/f.py"), checkout.join("f.py")).expect("leaf symlink");
    let result = read_checkout_source(&checkout, &checkout.join("f.py"), LIMIT);
    assert!(result.is_err(), "read through a leaf symlink: {result:?}");
}

#[test]
fn regular_file_in_the_checkout_reads_its_bytes() {
    let (_dir, root) = fixture();
    let checkout = checkout(&root);
    fs::create_dir(checkout.join("d")).expect("inner dir");
    fs::write(checkout.join("d/f.py"), INSIDE_BYTES).expect("inner file");
    let result = read_checkout_source(&checkout, &checkout.join("d/f.py"), LIMIT);
    assert_eq!(result, Ok(Some(INSIDE_BYTES.to_vec())));
}

#[test]
fn missing_leaf_in_the_checkout_is_none() {
    let (_dir, root) = fixture();
    let checkout = checkout(&root);
    fs::create_dir(checkout.join("d")).expect("inner dir");
    let result = read_checkout_source(&checkout, &checkout.join("d/none.py"), LIMIT);
    assert_eq!(result, Ok(None));
}

#[test]
fn missing_intermediate_directory_in_checkout_is_none() {
    let (_dir, root) = fixture();
    let checkout = checkout(&root);
    let result = read_checkout_source(&checkout, &checkout.join("missing/note.py"), LIMIT);
    assert_eq!(result, Ok(None));
}

#[test]
fn dangling_intermediate_link_is_not_a_missing_leaf() {
    let (_dir, root) = fixture();
    let checkout = checkout(&root);
    // Target remains inside checkout and does not exist; there is no external file.
    symlink("missing", checkout.join("sub")).expect("dangling in-tree link");
    let result = read_checkout_source(&checkout, &checkout.join("sub/note.py"), LIMIT);
    assert!(result.is_err(), "dangling intermediate link: {result:?}");
}

#[test]
fn regular_file_as_intermediate_component_is_refused() {
    let (_dir, root) = fixture();
    let checkout = checkout(&root);
    fs::write(checkout.join("sub"), INSIDE_BYTES).expect("regular intermediate component");
    let result = read_checkout_source(&checkout, &checkout.join("sub/note.py"), LIMIT);
    assert!(result.is_err(), "regular file intermediate: {result:?}");
}
