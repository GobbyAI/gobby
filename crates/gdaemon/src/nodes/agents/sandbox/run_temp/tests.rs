use super::RunTempBinding;
use std::fs::{self, File, Permissions};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;
use uuid::Uuid;

fn create_private(path: &Path) -> File {
    fs::create_dir(path).unwrap();
    fs::set_permissions(path, Permissions::from_mode(0o700)).unwrap();
    File::open(path).unwrap()
}

#[test]
fn run_temp_binding_round_trips_and_reopens_only_the_owned_run() {
    let root = tempfile::tempdir().unwrap();
    let parent = File::open(root.path()).unwrap();
    let temp_path = root.path().join("run-temp");
    let temp = create_private(&temp_path);
    let run = Uuid::new_v4();
    let binding = RunTempBinding::capture(run, &parent, "run-temp", &temp).unwrap();
    let raw = serde_json::to_vec(&binding).unwrap();
    let recovered: RunTempBinding = serde_json::from_slice(&raw).unwrap();

    let reopened = recovered.reopen(run, &parent).unwrap();
    let expected = temp.metadata().unwrap();
    let actual = reopened.metadata().unwrap();
    assert_eq!(
        (actual.dev(), actual.ino()),
        (expected.dev(), expected.ino())
    );
    assert!(recovered.reopen(Uuid::new_v4(), &parent).is_err());
    let other = tempfile::tempdir().unwrap();
    assert!(
        recovered
            .reopen(run, &File::open(other.path()).unwrap())
            .is_err()
    );
    assert!(RunTempBinding::capture(run, &parent, "../run-temp", &temp).is_err());
    assert!(temp_path.is_dir());
}

#[test]
fn run_temp_binding_refuses_a_replaced_name_and_a_symlink() {
    let root = tempfile::tempdir().unwrap();
    let parent = File::open(root.path()).unwrap();
    let temp_path = root.path().join("run-temp");
    let temp = create_private(&temp_path);
    let run = Uuid::new_v4();
    let binding = RunTempBinding::capture(run, &parent, "run-temp", &temp).unwrap();
    let moved = root.path().join("moved");

    fs::rename(&temp_path, &moved).unwrap();
    let replacement = create_private(&temp_path);
    assert!(binding.reopen(run, &parent).is_err());
    assert!(RunTempBinding::capture(run, &parent, "run-temp", &temp).is_err());
    drop(replacement);
    fs::remove_dir(&temp_path).unwrap();
    symlink(&moved, &temp_path).unwrap();
    assert!(binding.reopen(run, &parent).is_err());
    assert!(moved.is_dir());
    assert!(fs::symlink_metadata(temp_path).unwrap().is_symlink());
}
