use std::fs::{self, DirBuilder, File};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, symlink};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use bytes::Bytes;
use futures_util::{Stream, stream};
use tempfile::TempDir;

use super::{DownloadLimits, HeldFolder, resolve_artifact, resolve_whisper_pair};
use crate::stt::artifact::{PinnedArtifact, hold_artifact_cache};

const MODEL: PinnedArtifact = PinnedArtifact {
    repository: "fixture/model",
    revision: "fixture",
    filename: "model.bin",
    sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
};
const VAD: PinnedArtifact = PinnedArtifact {
    repository: "fixture/vad",
    revision: "fixture",
    filename: "vad.bin",
    sha256: "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
};

fn cache_fixture() -> io::Result<(TempDir, Arc<HeldFolder>)> {
    let root = tempfile::tempdir()?;
    let cache = root.path().join("cache");
    DirBuilder::new().mode(0o700).create(&cache)?;
    let held = hold_artifact_cache(&cache)?;
    Ok((root, Arc::new(held)))
}

fn chunks(data: &'static [u8]) -> impl Stream<Item = io::Result<Bytes>> {
    stream::iter([Ok(Bytes::from_static(data))])
}

fn read_all(mut file: File) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    file.read_to_end(&mut data)?;
    Ok(data)
}

#[tokio::test]
async fn verified_cache_hit_skips_fetch() -> io::Result<()> {
    let (root, cache) = cache_fixture()?;
    fs::write(root.path().join("cache").join(MODEL.filename), b"abc")?;
    let calls = AtomicUsize::new(0);
    let file = resolve_artifact(cache, &MODEL, DownloadLimits::default(), async || {
        calls.fetch_add(1, Ordering::Relaxed);
        Ok(chunks(b"unexpected"))
    })
    .await?;
    assert_eq!(read_all(file)?, b"abc");
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    Ok(())
}

#[tokio::test]
async fn missing_entry_publishes_verified_bytes_to_held_cache() -> io::Result<()> {
    let (root, cache) = cache_fixture()?;
    let original = root.path().join("cache");
    let held_path = root.path().join("renamed");
    fs::rename(&original, &held_path)?;
    DirBuilder::new().mode(0o700).create(&original)?;
    let calls = AtomicUsize::new(0);
    let file = resolve_artifact(cache, &MODEL, DownloadLimits::default(), async || {
        calls.fetch_add(1, Ordering::Relaxed);
        Ok(chunks(b"abc"))
    })
    .await?;
    assert_eq!(read_all(file)?, b"abc");
    assert_eq!(fs::read(held_path.join(MODEL.filename))?, b"abc");
    assert_eq!(fs::read_dir(held_path)?.count(), 1);
    assert_eq!(fs::read_dir(original)?.count(), 0);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    Ok(())
}

#[tokio::test]
async fn damaged_or_unconfined_cache_entries_never_fetch() -> io::Result<()> {
    let (root, cache) = cache_fixture()?;
    let entry = root.path().join("cache").join(MODEL.filename);
    fs::write(&entry, b"wrong")?;
    let calls = AtomicUsize::new(0);
    let fetch = async || {
        calls.fetch_add(1, Ordering::Relaxed);
        Ok(chunks(b"abc"))
    };
    let error = resolve_artifact(Arc::clone(&cache), &MODEL, DownloadLimits::default(), fetch)
        .await
        .expect_err("bad installed digest");
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(fs::read(&entry)?, b"wrong");
    fs::remove_file(&entry)?;
    let outside = root.path().join("outside");
    fs::write(&outside, b"abc")?;
    symlink(&outside, &entry)?;
    let error = resolve_artifact(cache, &MODEL, DownloadLimits::default(), fetch)
        .await
        .expect_err("cache name is a link");
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(fs::read_link(entry)?, outside);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    Ok(())
}

#[tokio::test]
async fn failed_fetch_bad_digest_and_excess_bytes_leave_no_entry() -> io::Result<()> {
    let (root, cache) = cache_fixture()?;
    let directory = root.path().join("cache");
    let error = resolve_artifact(
        Arc::clone(&cache),
        &MODEL,
        DownloadLimits::default(),
        async || Err::<stream::Empty<io::Result<Bytes>>, _>(io::ErrorKind::ConnectionReset.into()),
    )
    .await
    .expect_err("upstream refused");
    assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
    assert_eq!(fs::read_dir(&directory)?.count(), 0);

    let error = resolve_artifact(
        Arc::clone(&cache),
        &MODEL,
        DownloadLimits::default(),
        async || Ok(chunks(b"bad digest")),
    )
    .await
    .expect_err("digest mismatch");
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(fs::read_dir(&directory)?.count(), 0);

    let limits = DownloadLimits {
        max_bytes: 2,
        ..DownloadLimits::default()
    };
    let error = resolve_artifact(Arc::clone(&cache), &MODEL, limits, async || {
        Ok(stream::iter([
            Ok(Bytes::from_static(b"ab")),
            Ok(Bytes::from_static(b"c")),
        ]))
    })
    .await
    .expect_err("download exceeds its byte budget");
    assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
    assert_eq!(fs::read_dir(&directory)?.count(), 0);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn stalled_body_cleans_up_at_the_fetch_deadline() -> io::Result<()> {
    let (root, cache) = cache_fixture()?;
    let directory = root.path().join("cache");
    let limits = DownloadLimits::default();
    let started = tokio::time::Instant::now();
    let error = resolve_artifact(cache, &MODEL, limits, async || {
        Ok(stream::pending::<io::Result<Bytes>>())
    })
    .await
    .expect_err("download exceeds its time budget");
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(started.elapsed(), limits.timeout);
    assert_eq!(fs::read_dir(directory)?.count(), 0);
    Ok(())
}

#[tokio::test]
async fn concurrent_publication_does_not_replace_the_existing_entry() -> io::Result<()> {
    let (root, cache) = cache_fixture()?;
    let entry = root.path().join("cache").join(MODEL.filename);
    let error = resolve_artifact(cache, &MODEL, DownloadLimits::default(), async || {
        fs::write(&entry, b"other writer")?;
        Ok(chunks(b"abc"))
    })
    .await
    .expect_err("an existing invalid entry may not be replaced");
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(fs::read(entry)?, b"other writer");
    assert_eq!(fs::read_dir(root.path().join("cache"))?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn loader_consumes_verified_model_and_vad_files() -> io::Result<()> {
    let (root, _cache) = cache_fixture()?;
    let cache = root.path().join("cache");
    fs::write(cache.join(MODEL.filename), b"abc")?;
    let (model, vad) = resolve_whisper_pair(
        move || hold_artifact_cache(&cache),
        MODEL,
        VAD,
        DownloadLimits::default(),
        async { Ok(chunks(b"unexpected")) },
        async { Ok(chunks(b"hello")) },
    )
    .await?;
    assert_eq!(read_all(model)?, b"abc");
    assert_eq!(read_all(vad)?, b"hello");
    Ok(())
}
