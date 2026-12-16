use std::io::{self, Write};

use gobby_voice::stt::artifact::{ArtifactRequest, resolve_installed_artifact};

#[test]
fn refuses_unpinned_models_before_opening_cache() -> io::Result<()> {
    let result = resolve_installed_artifact(ArtifactRequest::Model("../base"), |filename| {
        panic!("unexpected cache open for {filename}");
    })?;
    assert!(result.is_none());
    Ok(())
}

#[test]
fn checks_alias_cache_entry_against_pinned_digest() -> io::Result<()> {
    let mut file = tempfile::tempfile()?;
    file.write_all(b"synthetic model bytes")?;
    let error = resolve_installed_artifact(ArtifactRequest::Model("turbo"), |filename| {
        assert_eq!(filename, "ggml-large-v3-turbo.bin");
        Ok(file)
    })
    .expect_err("the cache entry must match the pinned digest");
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    Ok(())
}

#[test]
fn opens_fixed_vad_name_and_preserves_open_errors() {
    for kind in [io::ErrorKind::NotFound, io::ErrorKind::PermissionDenied] {
        let error = resolve_installed_artifact(ArtifactRequest::Vad, |filename| {
            assert_eq!(filename, "ggml-silero-v5.1.2.bin");
            Err(kind.into())
        })
        .expect_err("the VAD opener error must propagate");
        assert_eq!(error.kind(), kind);
    }
}
