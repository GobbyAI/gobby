use std::fs;
use std::io::{self, Read};
use std::path::Path;

use gobby_core::files_home::held_folder::HeldFolder;
use gobby_voice::stt::artifact::open_cache_artifact;

const MODEL_FILE: &str = "ggml-base.bin";
const VAD_FILE: &str = "ggml-silero-v5.1.2.bin";

fn hold_fixture_cache(root: &Path) -> io::Result<HeldFolder> {
    let path = root.join("cache");
    fs::create_dir(&path)?;
    HeldFolder::hold(&path.canonicalize()?).map_err(io::Error::other)
}

#[test]
fn opens_confined_regular_artifact_and_preserves_missing_error() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let cache = hold_fixture_cache(root.path())?;
    fs::write(root.path().join("cache").join(MODEL_FILE), b"fixture model")?;

    let mut file = open_cache_artifact(&cache, MODEL_FILE)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    assert_eq!(bytes, b"fixture model");

    let missing = open_cache_artifact(&cache, VAD_FILE).expect_err("VAD is absent");
    assert_eq!(missing.kind(), io::ErrorKind::NotFound);
    Ok(())
}

#[test]
fn refuses_parent_path_escape() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let cache = hold_fixture_cache(root.path())?;
    fs::write(root.path().join(MODEL_FILE), b"outside cache")?;

    let error = open_cache_artifact(&cache, "../ggml-base.bin").expect_err("parent escape");
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    Ok(())
}

#[cfg(unix)]
#[test]
fn refuses_symlink_to_file_outside_cache() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let cache = hold_fixture_cache(root.path())?;
    let outside = root.path().join(MODEL_FILE);
    fs::write(&outside, b"outside cache")?;
    std::os::unix::fs::symlink(outside, root.path().join("cache").join(MODEL_FILE))?;

    let error = open_cache_artifact(&cache, MODEL_FILE).expect_err("symlink escape");
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    Ok(())
}

#[test]
fn refuses_non_regular_cache_entry() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let cache = hold_fixture_cache(root.path())?;
    fs::create_dir(root.path().join("cache").join(VAD_FILE))?;

    let error = open_cache_artifact(&cache, VAD_FILE).expect_err("directory is not a model");
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    Ok(())
}
