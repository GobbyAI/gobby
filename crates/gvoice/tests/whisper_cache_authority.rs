#![cfg(unix)]

use std::fs::{self, DirBuilder};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;

use gobby_voice::stt::artifact::{hold_artifact_cache, open_cache_artifact};

fn create_directory(path: &Path, mode: u32) -> io::Result<()> {
    DirBuilder::new().mode(mode).create(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[test]
fn holds_private_cache_for_the_existing_opener() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let cache = root.path().join("cache");
    create_directory(&cache, 0o700)?;
    fs::write(cache.join("ggml-base.bin"), b"fixture model")?;

    let held = hold_artifact_cache(&cache)?;
    let mut file = open_cache_artifact(&held, "ggml-base.bin")?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    assert_eq!(bytes, b"fixture model");
    assert_eq!(fs::read_dir(root.path())?.count(), 1);
    Ok(())
}

#[test]
fn refuses_cache_accessible_to_group_or_other() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    for (name, mode) in [("group", 0o750), ("other", 0o707)] {
        let cache = root.path().join(name);
        create_directory(&cache, mode)?;
        let error = hold_artifact_cache(&cache).expect_err("cache must be private");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }
    Ok(())
}

#[test]
fn refuses_cache_below_a_shared_writable_ancestor() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let ancestor = root.path().join("shared");
    create_directory(&ancestor, 0o770)?;
    let cache = ancestor.join("cache");
    create_directory(&cache, 0o700)?;

    let error = hold_artifact_cache(&cache).expect_err("ancestor must protect the cache");
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    Ok(())
}
